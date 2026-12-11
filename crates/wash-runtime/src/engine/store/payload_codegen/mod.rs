//! Generate canonical stream and future operations from an instantiated WIT type.
//! Host calls use list<T> so each item has the same pointer/length core ABI.

mod attach;
#[cfg(feature = "host-component-plugins")]
pub(crate) mod borrow_guard;
pub(crate) use attach::{attach, interface, is_codec_export};

use std::alloc::Layout;
use std::fmt::Write as _;

use anyhow::{Context as _, Result, ensure};
use wasmtime::component::{ResourceType, Type};

pub(crate) struct Guest {
    pub(crate) bytes: Vec<u8>,
    pub(crate) resources: Vec<ResourceType>,
}

#[derive(Clone)]
struct Value {
    ty: String,
    layout: Layout,
    clear: Option<usize>,
}

#[derive(Default)]
struct Types {
    guarded: bool,
    named: Vec<(String, Type)>,
    seen: Vec<(Type, Value)>,
    resources: Vec<ResourceType>,
    declarations: String,
    cleanup: String,
    functions: usize,
}

fn quoted(name: &str) -> String {
    let mut result = String::from("\"");
    for byte in name.bytes() {
        let _ = write!(result, "\\{byte:02x}");
    }
    result.push('"');
    result
}

fn tag_layout(cases: usize) -> Layout {
    match cases {
        0..=256 => Layout::new::<u8>(),
        257..=65536 => Layout::new::<u16>(),
        _ => Layout::new::<u32>(),
    }
}

impl Types {
    fn cleanup(&mut self, body: String) -> Option<usize> {
        if body.is_empty() {
            return None;
        }
        let idx = self.functions;
        self.functions += 1;
        let _ = writeln!(self.cleanup, "(func $clear{idx} (param $p i32) {body})");
        Some(idx)
    }

    fn fields(&mut self, values: &[Value]) -> Result<(Layout, String)> {
        let mut layout = Layout::from_size_align(0, 1)?;
        let mut clear = String::new();
        for value in values {
            let (next, offset) = layout.extend(value.layout)?;
            layout = next;
            if let Some(idx) = value.clear {
                writeln!(
                    clear,
                    "(call $clear{idx} (i32.add (local.get $p) (i32.const {offset})))"
                )?;
            }
        }
        Ok((layout.pad_to_align(), clear))
    }

    fn cases(&mut self, values: &[Option<Value>]) -> Result<(Layout, String)> {
        let tag = tag_layout(values.len());
        let max =
            |field: fn(&Layout) -> usize| values.iter().flatten().map(|v| field(&v.layout)).max();
        let union = Layout::from_size_align(
            max(Layout::size).unwrap_or(0),
            max(Layout::align).unwrap_or(1),
        )?;
        let (layout, offset) = tag.extend(union)?;
        let load = match tag.size() {
            1 => "i32.load8_u",
            2 => "i32.load16_u",
            _ => "i32.load",
        };
        let mut clear = String::new();
        for (case, value) in values.iter().enumerate() {
            if let Some(idx) = value.as_ref().and_then(|v| v.clear) {
                writeln!(
                    clear,
                    "(if (i32.eq ({load} (local.get $p)) (i32.const {case})) (then (call $clear{idx} (i32.add (local.get $p) (i32.const {offset})))))"
                )?;
            }
        }
        Ok((layout.pad_to_align(), clear))
    }

    fn list(&self, clear: Option<usize>, stride: usize, fixed: Option<u32>) -> String {
        let base = if fixed.is_some() {
            "(local.get $p)"
        } else {
            "(i32.load (local.get $p))"
        };
        let mut body = String::new();
        if let Some(idx) = clear {
            let len = fixed.map_or_else(
                || "(i32.load offset=4 (local.get $p))".into(),
                |n| format!("(i32.const {n})"),
            );
            let _ = write!(
                body,
                "(local $i i32) (block $done (loop $again
                (br_if $done (i32.ge_u (local.get $i) {len}))
                (call $clear{idx} (i32.add {base} (i32.mul (local.get $i) (i32.const {stride}))))
                (local.set $i (i32.add (local.get $i) (i32.const 1))) (br $again)))"
            );
        }
        if fixed.is_none() {
            let _ = write!(body, "(call $free {base})");
        }
        body
    }

    fn value(&mut self, ty: &Type) -> Result<Value> {
        if let Some((_, v)) = self.seen.iter().find(|(known, _)| same_payload(known, ty)) {
            return Ok(v.clone());
        }
        let prim = |name: &str, layout: Layout| (name.to_owned(), layout, String::new());
        let pair = Layout::new::<[u32; 2]>();
        let (body, layout, clear) = match ty {
            Type::Bool => prim("bool", Layout::new::<u8>()),
            Type::S8 => prim("s8", Layout::new::<u8>()),
            Type::U8 => prim("u8", Layout::new::<u8>()),
            Type::S16 => prim("s16", Layout::new::<u16>()),
            Type::U16 => prim("u16", Layout::new::<u16>()),
            Type::S32 => prim("s32", Layout::new::<u32>()),
            Type::U32 => prim("u32", Layout::new::<u32>()),
            Type::Char => prim("char", Layout::new::<u32>()),
            Type::S64 => prim("s64", Layout::new::<u64>()),
            Type::U64 => prim("u64", Layout::new::<u64>()),
            Type::Float32 => prim("f32", Layout::new::<u32>()),
            Type::Float64 => prim("f64", Layout::new::<u64>()),
            Type::ErrorContext => prim("error-context", Layout::new::<u32>()),
            Type::String => (
                "string".into(),
                pair,
                "(call $free (i32.load (local.get $p)))".into(),
            ),
            Type::Own(resource) | Type::Borrow(resource) => {
                let idx = if let Some(idx) = self.resources.iter().position(|r| r == resource) {
                    idx
                } else {
                    let idx = self.resources.len();
                    self.resources.push(*resource);
                    if self.guarded {
                        writeln!(
                            self.declarations,
                            "(import \"resource{idx}\" (type $resource{idx} (sub resource)))"
                        )?;
                    } else {
                        writeln!(
                            self.declarations,
                            "(import \"resource{idx}\" (type $import{idx} (sub resource))) (export $resource{idx} \"resource{idx}\" (type $import{idx}))"
                        )?;
                    }
                    idx
                };
                let ownership = if matches!(ty, Type::Own(_)) {
                    "own"
                } else {
                    "borrow"
                };
                (
                    format!("({ownership} $resource{idx})"),
                    Layout::new::<u32>(),
                    if self.guarded && matches!(ty, Type::Borrow(_)) {
                        format!("(call $drop{idx} (i32.load (local.get $p)))")
                    } else {
                        String::new()
                    },
                )
            }
            Type::List(list) => {
                let el = self.value(&list.ty())?;
                (
                    format!("(list {})", el.ty),
                    pair,
                    self.list(el.clear, el.layout.size(), None),
                )
            }
            Type::FixedLengthList(list) => {
                let el = self.value(&list.ty())?;
                let count = list.len();
                let layout = Layout::from_size_align(
                    el.layout
                        .size()
                        .checked_mul(usize::try_from(count)?)
                        .context("list is too large")?,
                    el.layout.align(),
                )?;
                (
                    format!("(list {} {count})", el.ty),
                    layout,
                    self.list(el.clear, el.layout.size(), Some(count)),
                )
            }
            Type::Map(map) => {
                let key = self.value(&map.key())?;
                let val = self.value(&map.value())?;
                let ty = format!("(map {} {})", key.ty, val.ty);
                let (layout, clear) = self.fields(&[key, val])?;
                let clear = self.cleanup(clear);
                (ty, pair, self.list(clear, layout.size(), None))
            }
            Type::Tuple(tuple) => {
                let values = tuple
                    .types()
                    .map(|t| self.value(&t))
                    .collect::<Result<Vec<_>>>()?;
                let types = values
                    .iter()
                    .map(|v| v.ty.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                let (layout, clear) = self.fields(&values)?;
                (format!("(tuple {types})"), layout, clear)
            }
            Type::Record(record) => {
                let mut body = String::from("(record");
                let mut values = Vec::new();
                for field in record.fields() {
                    let value = self.value(&field.ty)?;
                    write!(body, " (field {} {})", quoted(field.name), value.ty)?;
                    values.push(value);
                }
                body.push(')');
                let (layout, clear) = self.fields(&values)?;
                (body, layout, clear)
            }
            Type::Option(opt) => {
                let value = self.value(&opt.ty())?;
                let ty = format!("(option {})", value.ty);
                let (layout, clear) = self.cases(&[None, Some(value)])?;
                (ty, layout, clear)
            }
            Type::Result(result) => {
                let mut value = |t: Option<Type>| t.map(|t| self.value(&t)).transpose();
                let ok = value(result.ok())?;
                let err = value(result.err())?;
                let ty = format!(
                    "(result {} {})",
                    ok.as_ref().map_or("", |v| &v.ty),
                    err.as_ref()
                        .map_or_else(String::new, |v| format!("(error {})", v.ty))
                );
                let (layout, clear) = self.cases(&[ok, err])?;
                (ty, layout, clear)
            }
            Type::Variant(variant) => {
                let mut body = String::from("(variant");
                let mut values = Vec::new();
                for case in variant.cases() {
                    let value = case.ty.map(|t| self.value(&t)).transpose()?;
                    write!(
                        body,
                        " (case {} {})",
                        quoted(case.name),
                        value.as_ref().map_or("", |v| &v.ty)
                    )?;
                    values.push(value);
                }
                body.push(')');
                let (layout, clear) = self.cases(&values)?;
                (body, layout, clear)
            }
            Type::Enum(e) => {
                let names = e.names().map(quoted).collect::<Vec<_>>();
                (
                    format!("(enum {})", names.join(" ")),
                    tag_layout(names.len()),
                    String::new(),
                )
            }
            Type::Flags(f) => {
                let names = f.names().map(quoted).collect::<Vec<_>>();
                let n = names.len();
                let layout = match n {
                    0..=8 => Layout::new::<u8>(),
                    9..=16 => Layout::new::<u16>(),
                    _ => Layout::array::<u32>(n.div_ceil(32))?,
                };
                (
                    format!("(flags {})", names.join(" ")),
                    layout,
                    String::new(),
                )
            }
            Type::Stream(_) | Type::Future(_) => {
                let (kind, payload) = match ty {
                    Type::Stream(s) => ("stream", s.ty()),
                    Type::Future(f) => ("future", f.ty()),
                    _ => unreachable!(),
                };
                let el = payload
                    .map(|t| self.value(&t))
                    .transpose()?
                    .map_or_else(String::new, |v| v.ty);
                (
                    format!("({kind} {el})"),
                    Layout::new::<u32>(),
                    String::new(),
                )
            }
        };
        ensure!(
            layout.size() <= u32::MAX as usize,
            "canonical payload exceeds memory32"
        );
        let idx = self.seen.len();
        let named = matches!(
            ty,
            Type::Record(_) | Type::Enum(_) | Type::Flags(_) | Type::Variant(_)
        );
        writeln!(self.declarations, "(type $t{idx} {body})")?;
        let tyname = if named && self.guarded {
            let name = format!("payload{idx}");
            self.named.push((name.clone(), ty.clone()));
            writeln!(
                self.declarations,
                "(import \"{name}\" (type $named{idx} (eq $t{idx})))"
            )?;
            format!("$named{idx}")
        } else if named {
            writeln!(
                self.declarations,
                "(export $named{idx} \"payload{idx}\" (type $t{idx}))"
            )?;
            format!("$named{idx}")
        } else {
            format!("$t{idx}")
        };
        let value = Value {
            ty: tyname,
            layout,
            clear: self.cleanup(clear),
        };
        self.seen.push((ty.clone(), value.clone()));
        Ok(value)
    }
}

/// Compare the public resource identities at the leaves. A type obtained from
/// a compiled component has no instantiated resource table for Wasmtime's
/// aggregate equality implementation to consult.
pub(crate) fn same_payload(a: &Type, b: &Type) -> bool {
    fn optional(a: Option<Type>, b: Option<Type>) -> bool {
        match (a, b) {
            (Some(a), Some(b)) => same_payload(&a, &b),
            (None, None) => true,
            _ => false,
        }
    }
    match (a, b) {
        (Type::List(a), Type::List(b)) => same_payload(&a.ty(), &b.ty()),
        (Type::FixedLengthList(a), Type::FixedLengthList(b)) => {
            a.len() == b.len() && same_payload(&a.ty(), &b.ty())
        }
        (Type::Map(a), Type::Map(b)) => {
            same_payload(&a.key(), &b.key()) && same_payload(&a.value(), &b.value())
        }
        (Type::Option(a), Type::Option(b)) => same_payload(&a.ty(), &b.ty()),
        (Type::Result(a), Type::Result(b)) => {
            optional(a.ok(), b.ok()) && optional(a.err(), b.err())
        }
        (Type::Future(a), Type::Future(b)) => optional(a.ty(), b.ty()),
        (Type::Stream(a), Type::Stream(b)) => optional(a.ty(), b.ty()),
        (Type::Tuple(a), Type::Tuple(b)) => {
            a.types().len() == b.types().len()
                && a.types().zip(b.types()).all(|(a, b)| same_payload(&a, &b))
        }
        (Type::Record(a), Type::Record(b)) => {
            a.fields().len() == b.fields().len()
                && a.fields()
                    .zip(b.fields())
                    .all(|(a, b)| a.name == b.name && same_payload(&a.ty, &b.ty))
        }
        (Type::Variant(a), Type::Variant(b)) => {
            a.cases().len() == b.cases().len()
                && a.cases()
                    .zip(b.cases())
                    .all(|(a, b)| a.name == b.name && optional(a.ty, b.ty))
        }
        _ => a == b,
    }
}

/// Structural WIT identity. Resource imports are numbered by first use so
/// linked stores can compare layouts while retaining their own nominal bindings.
pub(crate) fn shape(ty: &Type) -> Result<String> {
    let mut types = Types::default();
    types.value(ty)?;
    Ok(types.declarations)
}

pub(crate) fn generate(ty: &Type, stream: bool) -> Result<Guest> {
    let mut types = Types::default();
    let value = types.value(ty)?;
    let cleanup = value.clear.map_or_else(String::new, |idx| {
        format!("(call $clear{idx} (local.get 0))")
    });
    writeln!(types.cleanup, "(func $clear (param i32) {cleanup})")?;
    let io = include_str!("io.wat")
        .replace("@KIND@", if stream { "stream" } else { "future" })
        .replace("@COUNT_TYPE@", if stream { "i32" } else { "" })
        .replace("@COUNT@", if stream { "(i32.const 1)" } else { "" })
        .replace(
            "@TRANSFERRED@",
            if stream {
                "(i32.shr_u (local.get $status) (i32.const 4))"
            } else {
                "(i32.eqz (local.get $status))"
            },
        )
        .replace("@SIZE@", &value.layout.size().to_string())
        .replace("@RELEASE@", &types.cleanup)
        .replace("$value", &value.ty);
    // A guest may return an imported reader unchanged. Wasmtime requires
    // different runtime instances for the resulting nonnumeric guest-to-guest copy.
    let mut imports = String::new();
    let mut bindings = String::new();
    for index in 0..types.resources.len() {
        writeln!(
            imports,
            "(import \"resource{index}\" (type $r{index} (sub resource)))"
        )?;
        writeln!(bindings, "(with \"resource{index}\" (type $r{index}))")?;
    }
    let bytes = wat::parse_str(format!(
        r#"(component {imports}
            (component $codec {} {} {io} {})
            (instance $input (instantiate $codec {bindings}))
            (instance $output (instantiate $codec {bindings}))
            (export "input" (instance $input))
            (export "output" (instance $output)))"#,
        types.declarations,
        include_str!("heap.wat"),
        include_str!("watch.wat")
    ))?;
    Ok(Guest {
        bytes,
        resources: types.resources,
    })
}
