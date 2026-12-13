//! `config/itc.toml`: what the recompiler can't find on its own.
use serde::Deserialize;

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The XEX, relative to the repository root (overridable on the command line).
    #[serde(default = "default_xex")]
    pub xex: String,
    /// Output directory for the generated crates, relative to the repository root.
    #[serde(default = "default_out")]
    pub out: String,
    /// Instructions per shard crate (address-contiguous).
    #[serde(default = "default_shard")]
    pub shard_insns: usize,
    /// Functions with more instructions than this go to `guest-big`.
    #[serde(default = "default_big")]
    pub big_function_insns: usize,
    /// Profiles of the guest crates (written to the root Cargo.toml).
    #[serde(default = "one")]
    pub dev_opt_level: u32,
    #[serde(default = "two")]
    pub release_opt_level: u32,
    #[serde(default = "one")]
    pub big_opt_level: u32,
    #[serde(default = "four")]
    pub codegen_units: u32,
    /// Data inside the code pages: never decoded or emitted.
    #[serde(default)]
    pub invalid_instructions: Vec<Range>,
    /// Function extents that override (or add to) .pdata and the analysis.
    #[serde(default)]
    pub functions: Vec<FunctionOverride>,
    /// Jump tables the analysis can't find: `bctr` address and targets.
    #[serde(default)]
    pub switch_overrides: Vec<SwitchOverride>,
    /// For the record (re-detected every run and checked against these).
    #[serde(default)]
    pub helpers: Option<Helpers>,
    #[serde(default)]
    pub setjmp: Option<SetJmp>,
    /// Guest registers in Rust locals inside functions, synced with the
    /// context at calls and returns (`crates/recomp/src/locals.rs`).
    #[serde(default)]
    pub register_locals: RegisterLocals,
}

/// Which functions keep guest registers in locals.
#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RegisterLocals {
    /// None: every register access goes through the context.
    Off,
    /// Functions that make no calls (the default: about 11% less guest CPU
    /// on the main thread; with calls, the syncs cost more than they save).
    #[default]
    Leaf,
    /// Every function the pass can handle.
    All,
}

impl std::str::FromStr for RegisterLocals {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "off" => Ok(Self::Off),
            "leaf" => Ok(Self::Leaf),
            "all" => Ok(Self::All),
            _ => Err(format!("register locals: off, leaf or all, not {s:?}")),
        }
    }
}

fn one() -> u32 {
    1
}
fn two() -> u32 {
    2
}
fn four() -> u32 {
    4
}
fn default_xex() -> String {
    "game/default.xex".into()
}
fn default_out() -> String {
    "generated".into()
}
fn default_shard() -> usize {
    30000
}
fn default_big() -> usize {
    4000
}

#[derive(Deserialize, Clone, Copy, Debug)]
#[serde(deny_unknown_fields)]
pub struct Range {
    pub start: u32,
    pub end: u32,
}

#[derive(Deserialize, Clone, Copy, Debug)]
#[serde(deny_unknown_fields)]
pub struct FunctionOverride {
    pub address: u32,
    pub size: u32,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct SwitchOverride {
    pub bctr: u32,
    pub targets: Vec<u32>,
}

#[derive(Deserialize, Clone, Debug, Default)]
pub struct Helpers {
    #[serde(default)]
    pub savegprlr_14: Option<u32>,
    #[serde(default)]
    pub restgprlr_14: Option<u32>,
    #[serde(default)]
    pub savefpr_14: Option<u32>,
    #[serde(default)]
    pub restfpr_14: Option<u32>,
    #[serde(default)]
    pub savevmx_14: Option<u32>,
    #[serde(default)]
    pub restvmx_14: Option<u32>,
    #[serde(default)]
    pub savevmx_64: Option<u32>,
    #[serde(default)]
    pub restvmx_64: Option<u32>,
}

#[derive(Deserialize, Clone, Debug, Default)]
pub struct SetJmp {
    pub setjmp: Option<u32>,
    pub longjmp: Option<u32>,
}

impl Config {
    pub fn load(path: &std::path::Path) -> anyhow::Result<Config> {
        let text = std::fs::read_to_string(path)?;
        Ok(toml::from_str(&text)?)
    }
}

/// `config/hooks.toml`: `hooks = [0x8XXXXXXX, ...]`.
#[derive(Deserialize, Default)]
pub struct Hooks {
    #[serde(default)]
    pub hooks: Vec<u32>,
}

/// `config/framerate.toml`: the frame-rate patch sites. The recompiler only
/// reads the instruction addresses (`[[insn]] addr = ...`); the runtime reads
/// the rules (crates/runtime/src/game/framerate.rs).
#[derive(Deserialize, Default)]
pub struct InsnHooks {
    #[serde(default)]
    pub insn: Vec<InsnHook>,
}

#[derive(Deserialize)]
pub struct InsnHook {
    pub addr: u32,
}
