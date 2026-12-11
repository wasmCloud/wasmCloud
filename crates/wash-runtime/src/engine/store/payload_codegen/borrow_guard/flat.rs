//! Move the canonical ABI's flat registers to and from the callback's private frame.
//! An indirect parameter or result already has exactly the layout the adapter needs.
use super::super::{Types, tag_layout};
use anyhow::{Context as _, Result};
use std::{alloc::Layout, fmt::Write};
use wasmtime::component::Type;

#[derive(Copy, Clone, Eq, PartialEq)]
pub(super) enum Register {
    I32,
    I64,
    F32,
    F64,
}

impl Register {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::I32 => "i32",
            Self::I64 => "i64",
            Self::F32 => "f32",
            Self::F64 => "f64",
        }
    }
    fn wide(self) -> bool {
        matches!(self, Self::I64 | Self::F64)
    }
    fn join(self, other: Self) -> Self {
        if self == other {
            self
        } else if self.wide() || other.wide() {
            Self::I64
        } else {
            Self::I32
        }
    }
    fn cast(self, to: Self, value: String) -> String {
        if self == to {
            return value;
        }
        let mut bits = match self {
            Self::F32 => format!("(i32.reinterpret_f32 {value})"),
            Self::F64 => format!("(i64.reinterpret_f64 {value})"),
            _ => value,
        };
        if self.wide() != to.wide() {
            let op = if to.wide() {
                "i64.extend_i32_u"
            } else {
                "i32.wrap_i64"
            };
            bits = format!("({op} {bits})");
        }
        match to {
            Self::F32 => format!("(f32.reinterpret_i32 {bits})"),
            Self::F64 => format!("(f64.reinterpret_i64 {bits})"),
            _ => bits,
        }
    }
}

enum Encoding {
    Scalar(Register, &'static str, &'static str),
    Fields(Vec<(usize, Plan)>),
    Cases {
        tag: Box<Plan>,
        payload: usize,
        cases: Vec<Option<Plan>>,
    },
    Indirect,
}

pub(super) struct Plan {
    pub(super) regs: Vec<Register>,
    encoding: Encoding,
}

impl Plan {
    fn scalar(reg: Register, load: &'static str, store: &'static str) -> Self {
        Self {
            regs: vec![reg],
            encoding: Encoding::Scalar(reg, load, store),
        }
    }
    fn indirect() -> Self {
        Self {
            regs: vec![Register::I32; 17],
            encoding: Encoding::Indirect,
        }
    }
    fn word() -> Self {
        Self::scalar(Register::I32, "i32.load", "i32.store")
    }
    fn tag(layout: Layout) -> Self {
        match layout.size() {
            1 => Self::scalar(Register::I32, "i32.load8_u", "i32.store8"),
            2 => Self::scalar(Register::I32, "i32.load16_u", "i32.store16"),
            _ => Self::word(),
        }
    }
    fn fields(fields: Vec<(usize, Self)>) -> Self {
        let regs: Vec<_> = fields
            .iter()
            .flat_map(|(_, p)| p.regs.iter().copied())
            .take(17)
            .collect();
        if regs.len() > 16 {
            return Self::indirect();
        }
        Self {
            regs,
            encoding: Encoding::Fields(fields),
        }
    }
    pub(super) fn params(types: &mut Types, args: &[Type]) -> Result<Self> {
        let mut fields = Vec::new();
        let mut layout = Layout::new::<()>();
        for ty in args {
            let (next, offset) = layout.extend(types.value(ty)?.layout)?;
            layout = next;
            fields.push((offset, Self::value(types, ty)?));
        }
        Ok(Self::fields(fields))
    }
    pub(super) fn value(types: &mut Types, ty: &Type) -> Result<Self> {
        use Register::*;
        Ok(match ty {
            Type::Bool | Type::U8 => Self::tag(Layout::new::<u8>()),
            Type::S8 => Self::scalar(I32, "i32.load8_s", "i32.store8"),
            Type::U16 => Self::tag(Layout::new::<u16>()),
            Type::S16 => Self::scalar(I32, "i32.load16_s", "i32.store16"),
            Type::S64 | Type::U64 => Self::scalar(I64, "i64.load", "i64.store"),
            Type::Float32 => Self::scalar(F32, "f32.load", "f32.store"),
            Type::Float64 => Self::scalar(F64, "f64.load", "f64.store"),
            Type::String | Type::List(_) | Type::Map(_) => {
                Self::fields(vec![(0, Self::word()), (4, Self::word())])
            }
            Type::FixedLengthList(list) => {
                let item = list.ty();
                let stride = types.value(&item)?.layout.size();
                let item_regs = Self::value(types, &item)?.regs.len();
                let count = list.len() as usize;
                if count.saturating_mul(item_regs) > 16 {
                    return Ok(Self::indirect());
                }
                if item_regs == 0 {
                    return Ok(Self::fields(vec![]));
                }
                Self::fields(
                    (0..count)
                        .map(|i| Ok((i * stride, Self::value(types, &item)?)))
                        .collect::<Result<_>>()?,
                )
            }
            Type::Tuple(t) => Self::params(types, &t.types().collect::<Vec<_>>())?,
            Type::Record(r) => Self::params(types, &r.fields().map(|f| f.ty).collect::<Vec<_>>())?,
            Type::Variant(v) => Self::cases(types, v.cases().map(|v| v.ty).collect())?,
            Type::Option(o) => Self::cases(types, vec![None, Some(o.ty())])?,
            Type::Result(r) => Self::cases(types, vec![r.ok(), r.err()])?,
            Type::Enum(e) => Self::tag(tag_layout(e.names().len())),
            Type::Flags(f) => {
                let n = f.names().len();
                if n <= 16 {
                    Self::tag(types.value(ty)?.layout)
                } else {
                    let words = n.div_ceil(32);
                    if words > 16 {
                        return Ok(Self::indirect());
                    }
                    Self::fields((0..words).map(|i| (4 * i, Self::word())).collect())
                }
            }
            _ => Self::word(),
        })
    }
    fn cases(types: &mut Types, variants: Vec<Option<Type>>) -> Result<Self> {
        let layout = tag_layout(variants.len());
        let mut align = 1;
        let mut cases = Vec::new();
        let mut regs = vec![Register::I32];
        for ty in variants {
            let Some(ty) = ty else {
                cases.push(None);
                continue;
            };
            align = align.max(types.value(&ty)?.layout.align());
            let p = Self::value(types, &ty)?;
            if p.regs.len() >= 16 {
                return Ok(Self::indirect());
            }
            for (i, &reg) in p.regs.iter().enumerate() {
                if let Some(joined) = regs.get_mut(i + 1) {
                    *joined = joined.join(reg);
                } else {
                    regs.push(reg);
                }
            }
            cases.push(Some(p));
        }
        Ok(Self {
            regs,
            encoding: Encoding::Cases {
                tag: Box::new(Self::tag(layout)),
                payload: layout.size().next_multiple_of(align),
                cases,
            },
        })
    }
    pub(super) fn moves(&self, pointer: &str, read: bool) -> Result<String> {
        let mut text = String::new();
        self.emit(&mut text, pointer, 0, 0, &self.regs, read)?;
        Ok(text)
    }
    fn emit(
        &self,
        out: &mut String,
        pointer: &str,
        offset: usize,
        start: usize,
        regs: &[Register],
        read: bool,
    ) -> Result<()> {
        let register = || {
            regs.get(start)
                .copied()
                .context("missing canonical register")
        };
        match &self.encoding {
            Encoding::Indirect => {
                anyhow::bail!("indirect canonical value requested as flat registers")
            }
            Encoding::Scalar(kind, load, store) => {
                let src = format!("(local.get $v{start})");
                if read {
                    let v = kind.cast(
                        register()?,
                        format!("({load} offset={offset} (local.get {pointer}))"),
                    );
                    writeln!(out, "(local.set $v{start} {v})")?;
                } else {
                    writeln!(
                        out,
                        "({store} offset={offset} (local.get {pointer}) {})",
                        register()?.cast(*kind, src)
                    )?;
                }
            }
            Encoding::Fields(fields) => {
                let mut i = start;
                for (pos, field) in fields {
                    field.emit(out, pointer, offset + pos, i, regs, read)?;
                    i += field.regs.len();
                }
            }
            Encoding::Cases {
                tag,
                payload,
                cases,
            } => {
                tag.emit(out, pointer, offset, start, regs, read)?;
                let tag = register()?.cast(Register::I32, format!("(local.get $v{start})"));
                for (i, case) in cases.iter().enumerate() {
                    if let Some(case) = case {
                        writeln!(out, "(if (i32.eq {tag} (i32.const {i})) (then")?;
                        case.emit(out, pointer, offset + payload, start + 1, regs, read)?;
                        writeln!(out, "))")?;
                    }
                }
            }
        }
        Ok(())
    }
}
