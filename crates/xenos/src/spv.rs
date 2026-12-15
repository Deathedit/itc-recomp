//! WGSL → naga (parse, validate) → SPIR-V, plus a small post-pass over
//! naga's output for what WGSL can't say:
//!
//! - **Combined image samplers.** WGSL has separate textures and samplers;
//!   the binding contract has one combined image sampler per texture
//!   binding. The WGSL declares each sampler in set `SAMPLER_SET` at its
//!   texture's binding; the pass retypes the texture variable as a
//!   sampled image, loads it where naga built an `OpSampledImage`, takes
//!   `OpImage` of it where naga used the bare image (size queries), and
//!   deletes the sampler variables.
//! - **One binding per fetch slot.** The WGSL gives 3D and cube textures
//!   bindings of their own (`binding::TEX3D`, `TEXCUBE`: naga takes one
//!   variable per binding); the pass puts every texture at its slot, so the
//!   texture set has 32 bindings (and fits a push descriptor set).
//! - **Point size.** The VS output at `POINT_SIZE_LOCATION` becomes the
//!   `PointSize` builtin.

use crate::Stage;
use crate::translate::{POINT_SIZE_LOCATION, SAMPLER_SET};
use anyhow::{Context, Result, anyhow, bail};
use std::collections::{HashMap, HashSet};

pub(crate) fn compile(wgsl: &str, stage: Stage) -> Result<Vec<u32>> {
    let module = naga::front::wgsl::parse_str(wgsl)
        .map_err(|e| anyhow!("WGSL parse: {}", e.emit_to_string(wgsl)))?;
    let info = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::SHADER_FLOAT16_IN_FLOAT32
            | naga::valid::Capabilities::IMMEDIATES,
    )
    .validate(&module)
    .map_err(|e| anyhow!("naga validation: {}", e.emit_to_string(wgsl)))?;
    let options = naga::back::spv::Options {
        lang_version: (1, 0),
        flags: naga::back::spv::WriterFlags::CLAMP_FRAG_DEPTH,
        // Identity: WGSL @group/@binding are the descriptor set/binding.
        fake_missing_bindings: true,
        bounds_check_policies: naga::proc::BoundsCheckPolicies {
            buffer: naga::proc::BoundsCheckPolicy::Restrict,
            ..Default::default()
        },
        force_loop_bounding: false,
        ..Default::default()
    };
    let pipeline = naga::back::spv::PipelineOptions {
        shader_stage: match stage {
            Stage::Vertex => naga::ShaderStage::Vertex,
            Stage::Pixel => naga::ShaderStage::Fragment,
        },
        entry_point: "main".into(),
    };
    let words = naga::back::spv::write_vec(&module, &info, &options, Some(&pipeline))
        .context("SPIR-V output")?;
    post_pass(words, stage)
}

// SPIR-V opcodes and enums used here.
const OP_NAME: u16 = 5;
const OP_MEMBER_NAME: u16 = 6;
const OP_TYPE_IMAGE: u16 = 25;
const OP_TYPE_SAMPLED_IMAGE: u16 = 27;
const OP_TYPE_POINTER: u16 = 32;
const OP_VARIABLE: u16 = 59;
const OP_LOAD: u16 = 61;
const OP_DECORATE: u16 = 71;
const OP_SAMPLED_IMAGE: u16 = 86;
const OP_IMAGE: u16 = 100;
const DEC_BUILTIN: u32 = 11;
const DEC_LOCATION: u32 = 30;
const DEC_BINDING: u32 = 33;
const DEC_DESCRIPTOR_SET: u32 = 34;
const BUILTIN_POINT_SIZE: u32 = 1;
const SC_UNIFORM_CONSTANT: u32 = 0;
const SC_OUTPUT: u32 = 3;

#[derive(Clone)]
struct Inst(Vec<u32>);

impl Inst {
    fn op(&self) -> u16 {
        (self.0[0] & 0xFFFF) as u16
    }
    fn new(op: u16, operands: &[u32]) -> Inst {
        let mut v = Vec::with_capacity(operands.len() + 1);
        v.push(((operands.len() as u32 + 1) << 16) | op as u32);
        v.extend_from_slice(operands);
        Inst(v)
    }
}

pub(crate) fn post_pass(words: Vec<u32>, stage: Stage) -> Result<Vec<u32>> {
    if words.len() < 5 || words[0] != 0x0723_0203 {
        bail!("not SPIR-V");
    }
    let mut header = words[..5].to_vec();
    let mut insts = Vec::new();
    let mut i = 5;
    while i < words.len() {
        let n = (words[i] >> 16) as usize;
        if n == 0 || i + n > words.len() {
            bail!("malformed SPIR-V at word {i}");
        }
        insts.push(Inst(words[i..i + n].to_vec()));
        i += n;
    }
    let mut bound = header[3];
    let mut fresh = || {
        let id = bound;
        bound += 1;
        id
    };

    // Decorations and declarations.
    let mut set_of: HashMap<u32, u32> = HashMap::new();
    let mut binding_of: HashMap<u32, u32> = HashMap::new();
    let mut pointers: HashMap<u32, (u32, u32)> = HashMap::new(); // id -> (class, pointee)
    let mut vars: HashMap<u32, (u32, u32)> = HashMap::new(); // id -> (ptr type, class)
    let mut sampled_of: HashMap<u32, u32> = HashMap::new(); // image type -> sampled image type
    for ins in &insts {
        let w = &ins.0;
        match ins.op() {
            OP_DECORATE if w.len() >= 4 && w[2] == DEC_DESCRIPTOR_SET => {
                set_of.insert(w[1], w[3]);
            }
            OP_DECORATE if w.len() >= 4 && w[2] == DEC_BINDING => {
                binding_of.insert(w[1], w[3]);
            }
            OP_TYPE_POINTER => {
                pointers.insert(w[1], (w[2], w[3]));
            }
            OP_VARIABLE => {
                vars.insert(w[2], (w[1], w[3]));
            }
            OP_TYPE_SAMPLED_IMAGE => {
                sampled_of.insert(w[2], w[1]);
            }
            _ => {}
        }
    }
    let tex_set = crate::binding::TEX_SET;
    let mut textures: HashMap<u32, u32> = HashMap::new(); // var -> image type
    let mut samplers: HashSet<u32> = HashSet::new();
    for (&var, &(ptr, class)) in &vars {
        if class != SC_UNIFORM_CONSTANT {
            continue;
        }
        match set_of.get(&var) {
            Some(&s) if s == tex_set => {
                let (_, pointee) = pointers[&ptr];
                textures.insert(var, pointee);
            }
            Some(&s) if s == SAMPLER_SET => {
                samplers.insert(var);
            }
            _ => {}
        }
    }
    // (A texture only queried for its size has no sampler: naga drops
    // unused globals. It becomes a combined image sampler all the same.)

    // Sampled image type and its pointer per image type, declared right
    // after the image type (moving naga's sampled image type there).
    // In id order: new ids are handed out here, and the output must not
    // depend on hash order (translations are cached by input).
    let image_types: std::collections::BTreeSet<u32> = textures.values().copied().collect();
    let mut si_type: HashMap<u32, u32> = HashMap::new();
    let mut si_ptr: HashMap<u32, u32> = HashMap::new();
    for &it in &image_types {
        si_type.insert(it, sampled_of.get(&it).copied().unwrap_or_else(&mut fresh));
        si_ptr.insert(it, fresh());
    }
    let moved: HashSet<u32> = image_types
        .iter()
        .filter_map(|it| sampled_of.get(it).copied())
        .collect();

    let mut out: Vec<Inst> = Vec::with_capacity(insts.len() + 16);
    // Loaded image id -> its variable.
    let mut image_var: HashMap<u32, u32> = HashMap::new();
    for ins in insts {
        let w = &ins.0;
        match ins.op() {
            OP_TYPE_SAMPLED_IMAGE if moved.contains(&w[1]) => continue,
            OP_TYPE_IMAGE if image_types.contains(&w[1]) => {
                let it = w[1];
                out.push(ins.clone());
                out.push(Inst::new(OP_TYPE_SAMPLED_IMAGE, &[si_type[&it], it]));
                out.push(Inst::new(
                    OP_TYPE_POINTER,
                    &[si_ptr[&it], SC_UNIFORM_CONSTANT, si_type[&it]],
                ));
            }
            OP_VARIABLE if textures.contains_key(&w[2]) => {
                let mut v = w.clone();
                v[1] = si_ptr[&textures[&w[2]]];
                out.push(Inst(v));
            }
            OP_VARIABLE if samplers.contains(&w[2]) => continue,
            OP_DECORATE | OP_NAME | OP_MEMBER_NAME if samplers.contains(&w[1]) => continue,
            // One binding per fetch slot, whatever the dimension.
            OP_DECORATE if w.len() >= 4 && w[2] == DEC_BINDING && textures.contains_key(&w[1]) => {
                let mut v = w.clone();
                v[3] %= crate::binding::TEX_SLOTS;
                out.push(Inst(v));
            }
            OP_LOAD if samplers.contains(&w[3]) => continue,
            OP_LOAD if textures.contains_key(&w[3]) => {
                let var = w[3];
                let it = textures[&var];
                let tmp = fresh();
                out.push(Inst::new(OP_LOAD, &[si_type[&it], tmp, var]));
                out.push(Inst::new(OP_IMAGE, &[it, w[2], tmp]));
                image_var.insert(w[2], var);
            }
            OP_SAMPLED_IMAGE => {
                let var = *image_var
                    .get(&w[3])
                    .ok_or_else(|| anyhow!("OpSampledImage of an unknown image"))?;
                out.push(Inst::new(OP_LOAD, &[w[1], w[2], var]));
            }
            OP_DECORATE
                if stage == Stage::Vertex
                    && w.len() >= 4
                    && w[2] == DEC_LOCATION
                    && w[3] == POINT_SIZE_LOCATION =>
            {
                if vars.get(&w[1]).map(|v| v.1) == Some(SC_OUTPUT) {
                    out.push(Inst::new(
                        OP_DECORATE,
                        &[w[1], DEC_BUILTIN, BUILTIN_POINT_SIZE],
                    ));
                } else {
                    out.push(ins.clone());
                }
            }
            _ => out.push(ins),
        }
    }
    header[3] = bound;
    let mut words = header;
    for ins in out {
        words.extend_from_slice(&ins.0);
    }
    Ok(words)
}
