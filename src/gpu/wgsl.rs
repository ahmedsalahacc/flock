//! WGSL shader code for each GPU step.
//!
//! Every kernel uses 256 threads per workgroup and a 2-D dispatch, so arrays
//! larger than 65,535 × 256 elements still fit the dispatch limits. Binding 0
//! is a small uniform with the element count (and, for reductions, where the
//! result goes).

use super::{GExpr, GpuFn, RedOp};
use crate::ast::LogicOp;

pub const WORKGROUP: u32 = 256;

/// Exact f32 constant (also works for inf and NaN).
fn constant(x: f32) -> String {
    format!("bitcast<f32>({}u)", x.to_bits())
}

fn expr(gf: &GpuFn, e: &GExpr) -> String {
    match e {
        GExpr::Const(x) => constant(*x),
        GExpr::Bool(b) => b.to_string(),
        GExpr::Param(_) | GExpr::Reduced(_) | GExpr::Len(_) => {
            format!("fk_scalars[{}u]", gf.scalar_index(e).expect("scalar"))
        }
        GExpr::Elem(k) => format!("e{k}"),
        GExpr::Local(l) => format!("t{l}"),
        // Only at the top of a body, where the kernel binds the lets.
        GExpr::Let(_, v) => expr(gf, v),
        GExpr::Neg(x) => format!("(-{})", expr(gf, x)),
        GExpr::Not(x) => format!("(!{})", expr(gf, x)),
        GExpr::Bin(op, a, b) => format!("({} {} {})", expr(gf, a), op.symbol(), expr(gf, b)),
        GExpr::Logic(op, a, b) => {
            let o = match op {
                LogicOp::And => "&&",
                LogicOp::Or => "||",
            };
            format!("({} {o} {})", expr(gf, a), expr(gf, b))
        }
        GExpr::Call(name, args) => {
            let a: Vec<String> = args.iter().map(|x| expr(gf, x)).collect();
            // WGSL's pow is undefined for a negative base; fk_pow matches
            // the CPU's.
            let name = if *name == "pow" { "fk_pow" } else { name };
            format!("{name}({})", a.join(", "))
        }
        GExpr::Select(c, t, o) => {
            format!("select({}, {}, {})", expr(gf, o), expr(gf, t), expr(gf, c))
        }
        GExpr::Arg(k) => format!("a{k}"),
        GExpr::Helper(h, args) => {
            let a: Vec<String> = args.iter().map(|x| expr(gf, x)).collect();
            format!("fk_h{h}({})", a.join(", "))
        }
    }
}

/// The helper functions the kernels call (`fn fk_h0(a0: f32) -> f32`),
/// one WGSL function per Flock function. Empty when there are none.
fn helper_fns(gf: &GpuFn) -> String {
    let mut s = String::new();
    for (i, h) in gf.helpers.iter().enumerate() {
        let params: Vec<String> = h
            .params
            .iter()
            .enumerate()
            .map(|(k, t)| format!("a{k}: {}", t.wgsl()))
            .collect();
        s.push_str(&format!(
            "// {}\nfn fk_h{i}({}) -> {} {{\n  return {};\n}}\n",
            h.name,
            params.join(", "),
            h.ret.wgsl(),
            expr(gf, &h.body)
        ));
    }
    s
}

const HEADER: &str = "struct FkMeta {\n  n: u32,\n  out_slot: u32,\n  is_final: u32,\n  pad: u32,\n}\n@group(0) @binding(0) var<uniform> fk_meta: FkMeta;\n";

/// `pow` as on the CPU: WGSL's `pow(x, y)` is undefined for `x < 0`, and
/// for `x == 0` when `y <= 0`.
fn pow_helper() -> String {
    let nan = constant(f32::NAN);
    let inf = constant(f32::INFINITY);
    format!(
        "fn fk_pow(x: f32, y: f32) -> f32 {{\n  if (y == 0.0) {{ return 1.0; }}\n  if (x == 0.0) {{ return select({inf}, 0.0, y > 0.0); }}\n  if (x > 0.0) {{ return pow(x, y); }}\n  if (y != floor(y)) {{ return {nan}; }}\n  let r = pow(-x, y);\n  return select(r, -r, fract(y * 0.5) != 0.0);\n}}\n"
    )
}

/// Shader for a map step. Returns the code and which inputs it binds
/// (inputs the body never reads are left out).
pub fn map_kernel(gf: &GpuFn, n_inputs: usize, body: &GExpr) -> (String, Vec<usize>, bool) {
    let used: Vec<usize> = (0..n_inputs)
        .filter(|k| body.uses_elem(*k as u32))
        .collect();
    let uses_scalars = body.uses_scalars();
    let mut s = String::from(HEADER);
    s.push_str(&pow_helper());
    s.push_str(&helper_fns(gf));
    for (b, k) in used.iter().enumerate() {
        s.push_str(&format!(
            "@group(0) @binding({}) var<storage, read> fk_in{k}: array<f32>;\n",
            b + 1
        ));
    }
    let out_binding = used.len() + 1;
    s.push_str(&format!(
        "@group(0) @binding({out_binding}) var<storage, read_write> fk_out: array<f32>;\n"
    ));
    if uses_scalars {
        s.push_str(&format!(
            "@group(0) @binding({}) var<storage, read> fk_scalars: array<f32>;\n",
            out_binding + 1
        ));
    }
    s.push_str(&format!(
        "@compute @workgroup_size({WORKGROUP})\nfn main(@builtin(local_invocation_id) lid: vec3<u32>, @builtin(workgroup_id) wid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {{\n  let i = (wid.x + wid.y * nwg.x) * {WORKGROUP}u + lid.x;\n  if (i >= fk_meta.n) {{ return; }}\n"
    ));
    for k in &used {
        s.push_str(&format!("  let e{k} = fk_in{k}[i];\n"));
    }
    let (lets, value) = body.split_lets();
    for (l, e) in lets.iter().enumerate() {
        s.push_str(&format!("  let t{l} = {};\n", expr(gf, e)));
    }
    s.push_str(&format!("  fk_out[i] = {};\n}}\n", expr(gf, value)));
    (s, used, uses_scalars)
}

fn identity(op: RedOp) -> String {
    match op {
        RedOp::Sum => constant(0.0),
        RedOp::Product => constant(1.0),
        RedOp::Max => constant(f32::NEG_INFINITY),
        RedOp::Min => constant(f32::INFINITY),
    }
}

fn combine(op: RedOp, a: &str, b: &str) -> String {
    match op {
        RedOp::Sum => format!("{a} + {b}"),
        RedOp::Product => format!("{a} * {b}"),
        RedOp::Max => format!("max({a}, {b})"),
        RedOp::Min => format!("min({a}, {b})"),
    }
}

/// Shader for one pass of a reduction: each workgroup combines 256 elements
/// in shared memory. The last pass (one workgroup) writes the result into
/// the scalars buffer; earlier passes write one partial result per workgroup.
pub fn reduce_kernel(op: RedOp) -> String {
    let mut s = String::from(HEADER);
    s.push_str("@group(0) @binding(1) var<storage, read> fk_input: array<f32>;\n");
    s.push_str("@group(0) @binding(2) var<storage, read_write> fk_partial: array<f32>;\n");
    s.push_str("@group(0) @binding(3) var<storage, read_write> fk_scalars: array<f32>;\n");
    s.push_str(&reduce_main(op, "v = fk_input[i];"));
    s
}

/// The first pass of a reduction fused with the map that feeds it: each
/// thread computes `body` for its element, then the workgroup combines them.
/// Bindings: the uniform, the inputs the body reads, the partial results,
/// then the scalars. Returns the code and which inputs it binds.
pub fn fused_reduce_kernel(
    gf: &GpuFn,
    op: RedOp,
    n_inputs: usize,
    body: &GExpr,
) -> (String, Vec<usize>) {
    let used: Vec<usize> = (0..n_inputs)
        .filter(|k| body.uses_elem(*k as u32))
        .collect();
    let mut s = String::from(HEADER);
    s.push_str(&pow_helper());
    s.push_str(&helper_fns(gf));
    for (b, k) in used.iter().enumerate() {
        s.push_str(&format!(
            "@group(0) @binding({}) var<storage, read> fk_in{k}: array<f32>;\n",
            b + 1
        ));
    }
    let next = used.len() + 1;
    s.push_str(&format!(
        "@group(0) @binding({next}) var<storage, read_write> fk_partial: array<f32>;\n"
    ));
    s.push_str(&format!(
        "@group(0) @binding({}) var<storage, read_write> fk_scalars: array<f32>;\n",
        next + 1
    ));
    let mut load = String::new();
    for k in &used {
        load.push_str(&format!("let e{k} = fk_in{k}[i]; "));
    }
    let (lets, value) = body.split_lets();
    for (l, e) in lets.iter().enumerate() {
        load.push_str(&format!("let t{l} = {}; ", expr(gf, e)));
    }
    load.push_str(&format!("v = {};", expr(gf, value)));
    s.push_str(&reduce_main(op, &load));
    (s, used)
}

/// The body of a reduction pass; `load` sets `v` for element `i`.
fn reduce_main(op: RedOp, load: &str) -> String {
    let mut s = format!("var<workgroup> tmp: array<f32, {WORKGROUP}>;\n");
    s.push_str(&format!(
        "@compute @workgroup_size({WORKGROUP})\nfn main(@builtin(local_invocation_id) lid: vec3<u32>, @builtin(workgroup_id) wid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {{\n  let wg = wid.x + wid.y * nwg.x;\n  let i = wg * {WORKGROUP}u + lid.x;\n  var v = {};\n  if (i < fk_meta.n) {{ {load} }}\n  tmp[lid.x] = v;\n  workgroupBarrier();\n  for (var s = {}u; s > 0u; s = s >> 1u) {{\n    if (lid.x < s) {{ tmp[lid.x] = {}; }}\n    workgroupBarrier();\n  }}\n  // A 2-D dispatch can launch more workgroups than there are partial\n  // results; those don't write. (Every thread still reaches each barrier:\n  // returning early before one crashes some drivers, e.g. WARP.)\n  if (lid.x == 0u && wg < (fk_meta.n + {}u) / {WORKGROUP}u) {{\n    if (fk_meta.is_final == 1u) {{ fk_scalars[fk_meta.out_slot] = tmp[0]; }} else {{ fk_partial[wg] = tmp[0]; }}\n  }}\n}}\n",
        identity(op),
        WORKGROUP / 2,
        combine(op, "tmp[lid.x]", "tmp[lid.x + s]"),
        WORKGROUP - 1
    ));
    s
}

/// The code of every shader a step uses, in order (a reduction whose first
/// pass is fused with a map uses two: the fused pass, then plain passes).
pub fn step_kernels(gf: &GpuFn, step: &super::Step) -> Vec<String> {
    match step {
        super::Step::Map { inputs, body, .. } => vec![map_kernel(gf, inputs.len(), body).0],
        super::Step::Reduce {
            inputs, body, op, ..
        } => {
            if step.is_plain_reduce() {
                vec![reduce_kernel(*op)]
            } else {
                vec![
                    fused_reduce_kernel(gf, *op, inputs.len(), body).0,
                    reduce_kernel(*op),
                ]
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::{ArraySource, GResult, Step};

    /// Parse and validate WGSL with naga, the same front end wgpu uses.
    fn validate(src: &str) {
        let module = wgpu::naga::front::wgsl::parse_str(src)
            .unwrap_or_else(|e| panic!("WGSL parse error: {}\n{src}", e.emit_to_string(src)));
        wgpu::naga::valid::Validator::new(
            wgpu::naga::valid::ValidationFlags::all(),
            wgpu::naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .unwrap_or_else(|e| panic!("WGSL validation error: {e:?}\n{src}"));
    }

    fn sample_fn() -> GpuFn {
        GpuFn {
            name: "f".into(),
            param_is_array: vec![true, true, false],
            n_scalar_params: 1,
            arrays: vec![
                ArraySource::Param(0),
                ArraySource::Param(1),
                ArraySource::Computed { len_of: 0 },
            ],
            same_len: vec![],
            n_reductions: 1,
            steps: vec![Step::Reduce {
                inputs: vec![0],
                body: GExpr::Elem(0),
                op: RedOp::Max,
                slot: 0,
                lines: vec![1],
            }],
            result: GResult::Array(2),
            helpers: vec![],
            kernels: Default::default(),
        }
    }

    #[test]
    fn map_kernels_are_valid_wgsl() {
        let gf = sample_fn();
        use crate::ast::BinOp;
        let body = GExpr::Select(
            Box::new(GExpr::Bin(
                BinOp::Gt,
                Box::new(GExpr::Elem(0)),
                Box::new(GExpr::Const(0.5)),
            )),
            Box::new(GExpr::Call(
                "exp",
                vec![GExpr::Bin(
                    BinOp::Sub,
                    Box::new(GExpr::Elem(0)),
                    Box::new(GExpr::Reduced(0)),
                )],
            )),
            Box::new(GExpr::Bin(
                BinOp::Mul,
                Box::new(GExpr::Param(0)),
                Box::new(GExpr::Elem(1)),
            )),
        );
        let (src, used, scalars) = map_kernel(&gf, 2, &body);
        assert_eq!(used, vec![0, 1]);
        assert!(scalars);
        validate(&src);

        // A body that ignores its inputs binds none of them.
        let (src, used, scalars) = map_kernel(&gf, 1, &GExpr::Const(f32::INFINITY));
        assert!(used.is_empty() && !scalars);
        validate(&src);
    }

    #[test]
    fn reduce_kernels_are_valid_wgsl() {
        for op in [RedOp::Sum, RedOp::Product, RedOp::Max, RedOp::Min] {
            validate(&reduce_kernel(op));
        }
    }

    #[test]
    fn fused_reduce_kernels_are_valid_wgsl() {
        use crate::ast::BinOp;
        let gf = sample_fn();
        // (x * y + param) reduced with max, reading inputs 0 and 1
        let body = GExpr::Bin(
            BinOp::Add,
            Box::new(GExpr::Bin(
                BinOp::Mul,
                Box::new(GExpr::Elem(0)),
                Box::new(GExpr::Elem(1)),
            )),
            Box::new(GExpr::Param(0)),
        );
        let (src, used) = fused_reduce_kernel(&gf, RedOp::Max, 2, &body);
        assert_eq!(used, vec![0, 1]);
        validate(&src);
        // only input 1 read
        let (src, used) = fused_reduce_kernel(&gf, RedOp::Sum, 2, &GExpr::Elem(1));
        assert_eq!(used, vec![1]);
        validate(&src);
    }

    /// Issue #40: kernels that call functions declared with `fn` (as
    /// WGSL functions) are valid, including the one-thread kernel that
    /// computes a scalar result, a helper returning bool, a helper calling
    /// another, and helpers in fused kernels.
    #[test]
    fn kernels_calling_helpers_are_valid_wgsl() {
        let src = "fn relu(x: f32) -> f32 { return if x > 0.0 { x } else { 0.0 } }
fn scale(x: f32, k: f32) -> f32 {
  let y = relu(x)
  return y * k
}
fn positive(x: f32) -> bool { return x > 0.0 }
fn add(a: f32, b: f32) -> f32 { return a + b }
fn direct(xs: [f32]) -> [f32] { return map(xs, relu) }
fn pairs(xs: [f32], ys: [f32]) -> [f32] { return zip_with(map(xs, relu), ys, add) }
fn total(xs: [f32], k: f32) -> f32 {
  let s = reduce(map(xs, (x) => if positive(x) { scale(x, k) } else { x }), (a, b) => a + b)
  return relu(s - 1.0)
}
let xs: [f32] = [1, 2]
show(await pod[gpu] direct(xs), await pod[gpu] pairs(xs, xs), await pod[gpu] total(xs, f32(2)))
";
        let (mut program, _) = crate::modules::load(src).expect("parses");
        let mut checker = crate::check::Checker::new(false);
        checker.check_program(&mut program).expect("checks");
        let fns = checker.gpu_fns();
        assert_eq!(fns.len(), 3);
        let mut helpers = 0;
        for gf in fns.values() {
            helpers += gf.helpers.len();
            let kernels: Vec<String> = gf.steps.iter().flat_map(|s| step_kernels(gf, s)).collect();
            assert!(kernels[0].contains("fn fk_h0("), "{}", kernels[0]);
            kernels.iter().for_each(|k| validate(k));
            if let GResult::Scalar(e) = &gf.result {
                let (k, _, _) = map_kernel(gf, 0, e);
                assert!(k.contains("fk_out[i] = fk_h1("), "{k}");
                validate(&k);
            }
        }
        assert_eq!(helpers, 1 + 2 + 3);
    }

    /// Above 65,535 × 256 elements the dispatch is 2-D and launches more
    /// workgroups than there are partial results; the extra ones must not
    /// write past the partial buffer. They must not return before a barrier
    /// either: WARP crashes on that.
    #[test]
    fn extra_reduce_workgroups_dont_write() {
        let src = reduce_kernel(RedOp::Sum);
        let guard = src
            .find("if (lid.x == 0u && wg < (fk_meta.n + 255u) / 256u) {")
            .expect("guard");
        assert!(guard < src.find("fk_partial[wg]").unwrap());
        assert!(guard > src.rfind("workgroupBarrier").unwrap());
        assert!(
            !src.contains("return;"),
            "no early return in a kernel with barriers"
        );
    }
}
