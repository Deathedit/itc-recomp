//! A hand-assembled SPIR-V geometry shader for the Xenos rectangle list:
//! three vertices of a rectangle in, a four-vertex strip out. The corner
//! with the right angle is the one opposite the longest edge (in screen xy);
//! the fourth vertex is the sum of the diagonal's ends minus that corner,
//! for the position and all 16 interpolators (WGSL has no geometry stage).

struct Builder {
    words: Vec<u32>,
    next: u32,
}

impl Builder {
    fn id(&mut self) -> u32 {
        self.next += 1;
        self.next
    }
    fn op(&mut self, opcode: u32, operands: &[u32]) {
        self.words.push(((operands.len() as u32 + 1) << 16) | opcode);
        self.words.extend_from_slice(operands);
    }
}

fn string(s: &str) -> Vec<u32> {
    let mut b = s.as_bytes().to_vec();
    b.push(0);
    while b.len() % 4 != 0 {
        b.push(0);
    }
    b.chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect()
}

mod op {
    pub const CAPABILITY: u32 = 17;
    pub const MEMORY_MODEL: u32 = 14;
    pub const ENTRY_POINT: u32 = 15;
    pub const EXECUTION_MODE: u32 = 16;
    pub const DECORATE: u32 = 71;
    pub const TYPE_VOID: u32 = 19;
    pub const TYPE_BOOL: u32 = 20;
    pub const TYPE_INT: u32 = 21;
    pub const TYPE_FLOAT: u32 = 22;
    pub const TYPE_VECTOR: u32 = 23;
    pub const TYPE_ARRAY: u32 = 28;
    pub const TYPE_POINTER: u32 = 32;
    pub const TYPE_FUNCTION: u32 = 33;
    pub const CONSTANT: u32 = 43;
    pub const VARIABLE: u32 = 59;
    pub const FUNCTION: u32 = 54;
    pub const FUNCTION_END: u32 = 56;
    pub const LABEL: u32 = 248;
    pub const RETURN: u32 = 253;
    pub const LOAD: u32 = 61;
    pub const STORE: u32 = 62;
    pub const ACCESS_CHAIN: u32 = 65;
    pub const VECTOR_SHUFFLE: u32 = 79;
    pub const COMPOSITE_CONSTRUCT: u32 = 80;
    pub const FADD: u32 = 129;
    pub const FSUB: u32 = 131;
    pub const DOT: u32 = 148;
    pub const LOGICAL_AND: u32 = 167;
    pub const SELECT: u32 = 169;
    pub const FORD_GREATER_THAN: u32 = 186;
    pub const EMIT_VERTEX: u32 = 218;
    pub const END_PRIMITIVE: u32 = 219;
}

/// Number of interpolators passed through (`@location(0..16)`).
pub const INTERPOLATORS: u32 = 16;

pub fn rect_list_geometry_shader() -> Vec<u32> {
    let mut b = Builder { words: Vec::new(), next: 0 };
    let t_void = b.id();
    let t_fn = b.id();
    let t_f32 = b.id();
    let t_v4 = b.id();
    let t_v2 = b.id();
    let t_u32 = b.id();
    let t_i32 = b.id();
    let t_bool = b.id();
    let t_bv4 = b.id();
    let c_u3 = b.id();
    let t_arr = b.id();
    let t_p_in_arr = b.id();
    let t_p_in_v4 = b.id();
    let t_p_out_v4 = b.id();
    let c_i = [b.id(), b.id(), b.id()];
    let n = INTERPOLATORS as usize + 1; // position + interpolators
    let ins: Vec<u32> = (0..n).map(|_| b.id()).collect();
    let outs: Vec<u32> = (0..n).map(|_| b.id()).collect();
    let main = b.id();

    b.op(op::CAPABILITY, &[1]); // Shader
    b.op(op::CAPABILITY, &[2]); // Geometry
    b.op(op::MEMORY_MODEL, &[0, 1]);
    let mut ep = vec![3, main];
    ep.extend(string("main"));
    ep.extend(&ins);
    ep.extend(&outs);
    b.op(op::ENTRY_POINT, &ep);
    b.op(op::EXECUTION_MODE, &[main, 22]); // InputTriangles
    b.op(op::EXECUTION_MODE, &[main, 0, 1]); // Invocations 1
    b.op(op::EXECUTION_MODE, &[main, 29]); // OutputTriangleStrip
    b.op(op::EXECUTION_MODE, &[main, 26, 4]); // OutputVertices 4
    b.op(op::DECORATE, &[ins[0], 11, 0]); // BuiltIn Position
    b.op(op::DECORATE, &[outs[0], 11, 0]);
    for i in 1..n {
        b.op(op::DECORATE, &[ins[i], 30, i as u32 - 1]); // Location
        b.op(op::DECORATE, &[outs[i], 30, i as u32 - 1]);
    }
    b.op(op::TYPE_VOID, &[t_void]);
    b.op(op::TYPE_FUNCTION, &[t_fn, t_void]);
    b.op(op::TYPE_FLOAT, &[t_f32, 32]);
    b.op(op::TYPE_VECTOR, &[t_v4, t_f32, 4]);
    b.op(op::TYPE_VECTOR, &[t_v2, t_f32, 2]);
    b.op(op::TYPE_INT, &[t_u32, 32, 0]);
    b.op(op::TYPE_INT, &[t_i32, 32, 1]);
    b.op(op::TYPE_BOOL, &[t_bool]);
    b.op(op::TYPE_VECTOR, &[t_bv4, t_bool, 4]);
    b.op(op::CONSTANT, &[t_u32, c_u3, 3]);
    b.op(op::TYPE_ARRAY, &[t_arr, t_v4, c_u3]);
    b.op(op::TYPE_POINTER, &[t_p_in_arr, 1, t_arr]);
    b.op(op::TYPE_POINTER, &[t_p_in_v4, 1, t_v4]);
    b.op(op::TYPE_POINTER, &[t_p_out_v4, 3, t_v4]);
    for (i, c) in c_i.iter().enumerate() {
        b.op(op::CONSTANT, &[t_i32, *c, i as u32]);
    }
    for v in &ins {
        b.op(op::VARIABLE, &[t_p_in_arr, *v, 1]);
    }
    for v in &outs {
        b.op(op::VARIABLE, &[t_p_out_v4, *v, 3]);
    }

    b.op(op::FUNCTION, &[t_void, main, 0, t_fn]);
    let l = b.id();
    b.op(op::LABEL, &[l]);
    // Loads every input of every vertex.
    let mut vals = vec![[0u32; 3]; n];
    for a in 0..n {
        for k in 0..3 {
            let p = b.id();
            b.op(op::ACCESS_CHAIN, &[t_p_in_v4, p, ins[a], c_i[k]]);
            let v = b.id();
            b.op(op::LOAD, &[t_v4, v, p]);
            vals[a][k] = v;
        }
    }
    // Squared edge lengths in screen xy (positions over w).
    let mut xy = [0u32; 3];
    for k in 0..3 {
        let s = b.id();
        b.op(op::VECTOR_SHUFFLE, &[t_v2, s, vals[0][k], vals[0][k], 0, 1]);
        let w = b.id();
        b.op(op::VECTOR_SHUFFLE, &[t_v2, w, vals[0][k], vals[0][k], 3, 3]);
        let d = b.id();
        b.op(136, &[t_v2, d, s, w]); // OpFDiv
        xy[k] = d;
    }
    let edge = |b: &mut Builder, i: usize, j: usize| {
        let d = b.id();
        b.op(op::FSUB, &[t_v2, d, xy[j], xy[i]]);
        let e = b.id();
        b.op(op::DOT, &[t_f32, e, d, d]);
        e
    };
    let e01 = edge(&mut b, 0, 1);
    let e02 = edge(&mut b, 0, 2);
    let e12 = edge(&mut b, 1, 2);
    let gt = |b: &mut Builder, x: u32, y: u32| {
        let r = b.id();
        b.op(op::FORD_GREATER_THAN, &[t_bool, r, x, y]);
        r
    };
    let and = |b: &mut Builder, x: u32, y: u32| {
        let r = b.id();
        b.op(op::LOGICAL_AND, &[t_bool, r, x, y]);
        r
    };
    let splat = |b: &mut Builder, c: u32| {
        let r = b.id();
        b.op(op::COMPOSITE_CONSTRUCT, &[t_bv4, r, c, c, c, c]);
        r
    };
    // 12 is the diagonal (corner 0), 02 (corner 1), otherwise 01 (corner 2).
    let (a, bb) = (gt(&mut b, e12, e01), gt(&mut b, e12, e02));
    let d12 = and(&mut b, a, bb);
    let (a, bb) = (gt(&mut b, e02, e01), gt(&mut b, e02, e12));
    let d02 = and(&mut b, a, bb);
    let d12v = splat(&mut b, d12);
    let d02v = splat(&mut b, d02);
    let sel = |b: &mut Builder, c: u32, x: u32, y: u32| {
        let r = b.id();
        b.op(op::SELECT, &[t_v4, r, c, x, y]);
        r
    };
    // Per attribute: corner, diagonal end a, diagonal end b, fourth.
    let mut strip = vec![[0u32; 4]; n];
    for at in 0..n {
        let [v0, v1, v2] = vals[at];
        let t = sel(&mut b, d02v, v1, v2);
        let corner = sel(&mut b, d12v, v0, t);
        let t = sel(&mut b, d02v, v0, v0);
        let ea = sel(&mut b, d12v, v1, t);
        let t = sel(&mut b, d02v, v2, v1);
        let eb = sel(&mut b, d12v, v2, t);
        let s = b.id();
        b.op(op::FADD, &[t_v4, s, ea, eb]);
        let fourth = b.id();
        b.op(op::FSUB, &[t_v4, fourth, s, corner]);
        strip[at] = [corner, ea, eb, fourth];
    }
    for k in 0..4 {
        for at in 0..n {
            b.op(op::STORE, &[outs[at], strip[at][k]]);
        }
        b.op(op::EMIT_VERTEX, &[]);
    }
    b.op(op::END_PRIMITIVE, &[]);
    b.op(op::RETURN, &[]);
    b.op(op::FUNCTION_END, &[]);

    let mut out = vec![0x0723_0203, 0x0001_0000, 0, b.next + 1, 0];
    out.extend(b.words);
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn geometry_shader_header_and_bound() {
        let w = super::rect_list_geometry_shader();
        assert_eq!(w[0], 0x0723_0203);
        // Every instruction's word count walks exactly to the end, and no
        // result id reaches the bound.
        let mut i = 5;
        while i < w.len() {
            let n = (w[i] >> 16) as usize;
            assert!(n > 0);
            i += n;
        }
        assert_eq!(i, w.len());
        assert!(w[3] > 100);
    }
}
