//! A cancellable guest task surrounds a host callback carrying scoped borrows.
//! The outer task acknowledges cancellation only after Rust has released the loans.
pub(crate) mod control;
mod flat;
mod interface;
mod link;

use super::{Types, quoted};
use anyhow::Result;
use flat::{Plan, Register};
pub(crate) use link::prepare;
use std::{alloc::Layout, fmt::Write};
use wasmtime::component::{ResourceType, Type, types::ComponentFunc};

struct Guard {
    bytes: Vec<u8>,
    resources: Vec<ResourceType>,
    named: Vec<(String, Type)>,
}

pub(crate) fn has_borrow(ty: &Type) -> bool {
    match ty {
        Type::Borrow(_) => true,
        Type::Tuple(v) => v.types().any(|t| has_borrow(&t)),
        Type::Record(v) => v.fields().any(|f| has_borrow(&f.ty)),
        Type::Variant(v) => v.cases().filter_map(|c| c.ty).any(|t| has_borrow(&t)),
        Type::Option(v) => has_borrow(&v.ty()),
        Type::Result(v) => v.ok().iter().chain(v.err().iter()).any(has_borrow),
        Type::List(v) => has_borrow(&v.ty()),
        Type::FixedLengthList(v) => has_borrow(&v.ty()),
        Type::Map(v) => has_borrow(&v.key()) || has_borrow(&v.value()),
        _ => false,
    }
}

fn registers(regs: &[Register], word: &str, named: bool) -> String {
    regs.iter()
        .enumerate()
        .map(|(i, r)| {
            if named {
                format!("({word} $v{i} {})", r.name())
            } else {
                format!("({word} {})", r.name())
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}
fn locals(regs: &[Register]) -> String {
    (0..regs.len())
        .map(|i| format!("(local.get $v{i})"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn generate(func: &ComponentFunc) -> Result<Guard> {
    let mut types = Types {
        guarded: true,
        ..Default::default()
    };
    let mut signature = String::from("async");
    let mut args = Vec::new();
    let mut values = Vec::new();
    for (name, ty) in func.params() {
        let value = types.value(&ty)?;
        write!(signature, " (param {} {})", quoted(name), value.ty)?;
        args.push(ty);
        values.push(value);
    }
    let result = func.results().next();
    let result_value = result.as_ref().map(|ty| types.value(ty)).transpose()?;
    let result_decl = result_value
        .as_ref()
        .map(|v| format!("(result {})", v.ty))
        .unwrap_or_default();
    write!(signature, " {result_decl}")?;
    let params = Plan::params(&mut types, &args)?;
    let plan = result
        .as_ref()
        .map(|ty| Plan::value(&mut types, ty))
        .transpose()?;
    let (args_layout, mut clear_args) = types.fields(&values)?;
    let mut frame = Layout::array::<u32>(4)?;
    let lift_params;
    let save_args;
    if params.regs.len() > 16 {
        lift_params = "(param $input i32)".to_string();
        save_args = "(local.set $p (local.get $input))".to_string();
        clear_args.push_str("(call $free (local.get $p))");
    } else {
        let (next, pos) = frame.extend(args_layout)?;
        frame = next;
        lift_params = registers(&params.regs, "param", true);
        save_args = format!(
            "(local.set $p (i32.add (local.get $frame) (i32.const {pos}))) {}",
            params.moves("$p", false)?
        );
    }
    let (frame, ret_offset) = frame.extend(
        result_value
            .as_ref()
            .map_or(Layout::new::<()>(), |v| v.layout),
    )?;
    let mut lower_params = if params.regs.len() > 4 {
        "(param i32)".into()
    } else {
        registers(&params.regs, "param", false)
    };
    let mut lower_values = if params.regs.len() > 4 {
        "(local.get $p)".into()
    } else {
        locals(&params.regs)
    };
    if result.is_some() {
        lower_params.push_str(" (param i32)");
        write!(
            lower_values,
            " (i32.add (local.get $frame) (i32.const {ret_offset}))"
        )?;
    }
    let (return_params, return_locals, load_result, return_values) = match plan {
        Some(p) if p.regs.len() > 16 => (
            "(param i32)".into(),
            String::new(),
            String::new(),
            "(local.get $r)".into(),
        ),
        Some(p) => (
            registers(&p.regs, "param", false),
            registers(&p.regs, "local", true),
            p.moves("$r", true)?,
            locals(&p.regs),
        ),
        None => Default::default(),
    };
    let mut drops = String::new();
    let mut imports = String::new();
    let mut exports = String::new();
    for i in 0..types.resources.len() {
        writeln!(
            drops,
            "(core func $drop{i} (canon resource.drop $resource{i}))"
        )?;
        writeln!(
            imports,
            "(import \"\" \"drop{i}\" (func $drop{i} (param i32)))"
        )?;
        writeln!(exports, "(export \"drop{i}\" (func $drop{i}))")?;
    }
    let clear_result = result_value
        .and_then(|v| v.clear)
        .map(|i| format!("(call $clear{i} (local.get $r))"))
        .unwrap_or_default();
    let frame_size = u32::try_from(frame.pad_to_align().size())?.to_string();
    let wat = include_str!("guard.wat")
        .replace("@HEAP@", include_str!("../heap.wat"))
        .replace("@TYPES@", &types.declarations)
        .replace("@SIGNATURE@", &signature)
        .replace("@LOWER_PARAMS@", &lower_params)
        .replace("@LOWER_VALUES@", &lower_values)
        .replace("@LIFT_PARAMS@", &lift_params)
        .replace("@SAVE_ARGS@", &save_args)
        .replace("@RESULT@", &result_decl)
        .replace("@RETURN_PARAMS@", &return_params)
        .replace("@RETURN_LOCALS@", &return_locals)
        .replace("@RETURN_VALUES@", &return_values)
        .replace("@LOAD_RESULT@", &load_result)
        .replace("@CLEAR_RESULT@", &clear_result)
        .replace("@CLEAR_ARGS@", &clear_args)
        .replace("@CLEANUP@", &types.cleanup)
        .replace("@DROPS@", &drops)
        .replace("@DROP_IMPORTS@", &imports)
        .replace("@DROP_EXPORTS@", &exports)
        .replace("@RET_OFFSET@", &ret_offset.to_string())
        .replace("@SIZE@", &frame_size);
    Ok(Guard {
        bytes: wat::parse_str(wat)?,
        resources: types.resources,
        named: types.named,
    })
}
