//! Replace workload-facing imported instances before the plugin uses them.
//! Type and resource exports keep their original identities across the wrapper.
use super::{Guard, generate, has_borrow, interface::facade};
use crate::engine::store::payload_codegen::same_payload;
use anyhow::{Context as _, Result, ensure};
use std::collections::{BTreeMap, BTreeSet};
use wasm_encoder::{
    Alias, Component, ComponentAliasSection, ComponentExportKind as Kind, ComponentImportSection,
    ComponentInstanceSection, ComponentSectionId, ComponentTypeRef, ComponentTypeSection,
    PrimitiveValType, RawSection,
    reencode::{Error, Reencode, ReencodeComponent, component_utils},
};
use wasmparser::{Parser, Payload, Validator, WasmFeatures};
use wasmtime::component::{Component as Compiled, types::ComponentItem};

pub(crate) const CONTROLS: [&str; 3] = [
    "wasmcloud-borrow-begin",
    "wasmcloud-borrow-stop",
    "wasmcloud-borrow-end",
];

#[derive(Clone, Copy, Default)]
struct Counts([u32; 5]);

// The component model keeps one independent index space for each item kind.
fn slot<T>([types, funcs, instances, components, modules]: [T; 5], kind: Kind) -> T {
    match kind {
        Kind::Type => types,
        Kind::Func => funcs,
        Kind::Instance => instances,
        Kind::Component => components,
        Kind::Module => modules,
        Kind::Value => unreachable!(),
    }
}

impl Counts {
    fn take(&mut self, kind: Kind) -> u32 {
        let count = slot(self.0.each_mut(), kind);
        let index = *count;
        *count += 1;
        index
    }
}

#[derive(Default)]
struct Shifts([BTreeMap<u32, u32>; 5]);

impl Shifts {
    fn index(&self, kind: Kind, index: u32) -> u32 {
        index
            + slot(self.0.each_ref(), kind)
                .range(..=index)
                .next_back()
                .map_or(0, |(_, shift)| *shift)
    }
    fn next(&self, mut counts: Counts) -> Counts {
        for (index, shifts) in counts.0.iter_mut().zip(&self.0) {
            *index += shifts
                .range(..=*index)
                .next_back()
                .map_or(0, |(_, shift)| *shift);
        }
        counts
    }
    fn update(&mut self, original: Counts, now: Counts) {
        for ((map, original), now) in self.0.iter_mut().zip(original.0).zip(now.0) {
            map.insert(original, now - original);
        }
    }
}

struct Pass<'a> {
    compiled: &'a Compiled,
    interfaces: &'a BTreeSet<String>,
    sections: BTreeMap<u64, Counts>,
    shifts: Shifts,
    instances: BTreeMap<u32, u32>,
    bindings: Vec<(ComponentItem, u32)>,
    controls: Option<[u32; 3]>,
    depth: u32,
}

fn indices(out: &mut Component, next: &mut Counts, instance: u32, kind: Kind, name: &str) -> u32 {
    out.section(ComponentAliasSection::new().alias(Alias::InstanceExport {
        instance,
        kind,
        name,
    }));
    next.take(kind)
}

impl Pass<'_> {
    fn insert(
        &mut self,
        out: &mut Component,
        imports: wasmparser::ComponentImportSectionReader<'_>,
    ) -> Result<()> {
        let mut before = *self
            .sections
            .get(&imports.range().start)
            .context("missing validated import section")?;
        let mut roots = Vec::new();
        for item in imports {
            let item = item?;
            let kind = match item.ty.kind() {
                wasmparser::ComponentExternalKind::Type => Kind::Type,
                wasmparser::ComponentExternalKind::Instance => Kind::Instance,
                wasmparser::ComponentExternalKind::Func => Kind::Func,
                wasmparser::ComponentExternalKind::Component => Kind::Component,
                wasmparser::ComponentExternalKind::Module => Kind::Module,
                _ => continue,
            };
            let original = before.take(kind);
            let index = self.shifts.index(kind, original);
            roots.push((item.name.name, original, index));
        }
        let mut next = self.shifts.next(before);
        let world = self.compiled.component_type();
        let engine = self.compiled.engine();
        for (name, orig, index) in roots {
            let item = world
                .get_import(engine, name)
                .context("missing original plugin import")?
                .ty;
            let ComponentItem::ComponentInstance(instance) = item else {
                if matches!(item, ComponentItem::Type(_) | ComponentItem::Resource(_)) {
                    self.bindings.push((item, index));
                }
                continue;
            };
            let guarded = self.interfaces.contains(name);
            let mut fields = Vec::new();
            for (field, item) in instance.exports(engine) {
                let kind = match &item.ty {
                    ComponentItem::Type(_) | ComponentItem::Resource(_) => Kind::Type,
                    _ if !guarded => continue,
                    ComponentItem::ComponentFunc(_) => Kind::Func,
                    ComponentItem::ComponentInstance(_) => Kind::Instance,
                    ComponentItem::Component(_) => Kind::Component,
                    ComponentItem::Module(_) => Kind::Module,
                    _ => anyhow::bail!("unsupported core function in a workload interface"),
                };
                let id = indices(out, &mut next, index, kind, field);
                if kind == Kind::Type {
                    self.bindings.push((item.ty.clone(), id));
                }
                fields.push((field, kind, id, item.ty));
            }
            if !guarded {
                continue;
            }
            let controls = *self.controls.get_or_insert_with(|| {
                let mut types = ComponentTypeSection::new();
                use PrimitiveValType::{Bool, U32};
                types
                    .function()
                    .params([] as [(&str, PrimitiveValType); 0])
                    .result(Some(U32.into()));
                types.function().params([("id", U32)]).result(None);
                types
                    .function()
                    .params([("id", U32)])
                    .result(Some(Bool.into()));
                out.section(&types);
                let mut imports = ComponentImportSection::new();
                let ids = CONTROLS.map(|op| {
                    imports.import(op, ComponentTypeRef::Func(next.take(Kind::Type)));
                    next.take(Kind::Func)
                });
                out.section(&imports);
                ids
            });
            for (_, _, index, item) in &mut fields {
                let ComponentItem::ComponentFunc(func) = item else {
                    continue;
                };
                if !func.params().any(|(_, ty)| has_borrow(&ty)) {
                    continue;
                }
                let guard = generate(func)?;
                let mut args = vec![("route".to_string(), Kind::Func, *index)];
                for (name, id) in ["begin", "stop", "end"].into_iter().zip(controls) {
                    args.push((name.into(), Kind::Func, id));
                }
                let instance = self.instantiate(out, &mut next, guard, args)?;
                *index = indices(out, &mut next, instance, Kind::Func, "call");
            }
            let instance = if fields.iter().any(|(name, _, _, _)| name.starts_with('[')) {
                let args = fields
                    .iter()
                    .enumerate()
                    .filter(|(_, (_, kind, _, _))| *kind == Kind::Func)
                    .map(|(i, (_, kind, id, _))| (format!("func{i}"), *kind, *id))
                    .collect();
                self.instantiate(out, &mut next, facade(&fields)?, args)?
            } else {
                out.section(
                    ComponentInstanceSection::new()
                        .export_items(fields.iter().map(|(name, kind, id, _)| (*name, *kind, *id))),
                );
                next.take(Kind::Instance)
            };
            self.instances.insert(orig, instance);
        }
        self.shifts.update(before, next);
        Ok(())
    }
    fn instantiate(
        &self,
        out: &mut Component,
        next: &mut Counts,
        guard: Guard,
        mut args: Vec<(String, Kind, u32)>,
    ) -> Result<u32> {
        for (i, resource) in guard.resources.into_iter().enumerate() {
            let (_, id) = self
                .bindings
                .iter()
                .find(|(ty, _)| matches!(ty,ComponentItem::Resource(r) if *r==resource))
                .context("missing nominal resource for guarded workload call")?;
            args.push((format!("resource{i}"), Kind::Type, *id));
        }
        for (name, t) in guard.named {
            let (_, id) = self
                .bindings
                .iter()
                .find(|(ty, _)| matches!(ty,ComponentItem::Type(r) if same_payload(&t,r)))
                .context("missing named type for guarded workload call")?;
            args.push((name, Kind::Type, *id));
        }
        out.section(&RawSection {
            id: ComponentSectionId::Component.into(),
            data: &guard.bytes,
        });
        out.section(ComponentInstanceSection::new().instantiate(next.take(Kind::Component), args));
        Ok(next.take(Kind::Instance))
    }
}

impl Reencode for Pass<'_> {
    type Error = std::io::Error;
}
impl ReencodeComponent for Pass<'_> {
    fn push_depth(&mut self) {
        self.depth += 1;
    }
    fn pop_depth(&mut self) {
        self.depth -= 1;
    }
    fn component_instance_index(&mut self, i: u32) -> u32 {
        if self.depth == 0 {
            self.instances
                .get(&i)
                .copied()
                .unwrap_or_else(|| self.shifts.index(Kind::Instance, i))
        } else {
            i
        }
    }
    fn component_type_index(&mut self, i: u32) -> u32 {
        self.outer_component_type_index(0, i)
    }
    fn component_index(&mut self, i: u32) -> u32 {
        self.outer_component_index(0, i)
    }
    fn module_index(&mut self, i: u32) -> u32 {
        self.outer_module_index(0, i)
    }
    fn component_func_index(&mut self, i: u32) -> u32 {
        if self.depth == 0 {
            self.shifts.index(Kind::Func, i)
        } else {
            i
        }
    }
    fn outer_component_type_index(&mut self, count: u32, i: u32) -> u32 {
        if count == self.depth {
            self.shifts.index(Kind::Type, i)
        } else {
            i
        }
    }
    fn outer_component_index(&mut self, count: u32, i: u32) -> u32 {
        if count == self.depth {
            self.shifts.index(Kind::Component, i)
        } else {
            i
        }
    }
    fn outer_module_index(&mut self, count: u32, i: u32) -> u32 {
        if count == self.depth {
            self.shifts.index(Kind::Module, i)
        } else {
            i
        }
    }
    fn parse_component_submodule(
        &mut self,
        out: &mut Component,
        _: Parser,
        bytes: &[u8],
    ) -> Result<(), Error<Self::Error>> {
        out.section(&RawSection {
            id: ComponentSectionId::CoreModule.into(),
            data: bytes,
        });
        Ok(())
    }
    fn parse_component_payload(
        &mut self,
        out: &mut Component,
        payload: Payload<'_>,
        bytes: &[u8],
    ) -> Result<(), Error<Self::Error>> {
        if self.depth == 0
            && let Payload::ComponentImportSection(imports) = payload
        {
            out.section(&{
                let mut section = ComponentImportSection::new();
                self.parse_component_import_section(&mut section, imports.clone())?;
                section
            });
            return self
                .insert(out, imports)
                .map_err(|e| Error::UserError(std::io::Error::other(e)));
        }
        component_utils::parse_component_payload(self, out, payload, bytes)
    }
}

pub(crate) fn prepare(
    compiled: &Compiled,
    bytes: &[u8],
    interfaces: &BTreeSet<String>,
) -> Result<Vec<u8>> {
    let world = compiled.component_type();
    ensure!(
        CONTROLS
            .iter()
            .all(|name| world.get_import(compiled.engine(), name).is_none()),
        "plugin imports a reserved borrow adapter function"
    );
    let mut validator = Validator::new_with_features(WasmFeatures::all());
    let mut sections = BTreeMap::new();
    let mut depth = 0;
    for p in Parser::new(0).parse_all(bytes) {
        let p = p?;
        if depth == 0
            && let Payload::ComponentImportSection(s) = &p
        {
            let types = validator.types(0).context("missing root component types")?;
            sections.insert(
                s.range().start,
                Counts([
                    types.component_type_count(),
                    types.component_function_count(),
                    types.component_instance_count(),
                    types.component_count(),
                    types.module_count(),
                ]),
            );
        }
        match p {
            Payload::ModuleSection { .. } | Payload::ComponentSection { .. } => depth += 1,
            Payload::End(_) if depth > 0 => depth -= 1,
            _ => {}
        }
        validator.payload(&p)?;
    }
    let mut pass = Pass {
        compiled,
        interfaces,
        sections,
        shifts: Default::default(),
        instances: Default::default(),
        bindings: Vec::new(),
        controls: None,
        depth: 0,
    };
    let mut out = Component::new();
    pass.parse_component(&mut out, Parser::new(0), bytes)?;
    ensure!(
        pass.controls.is_some(),
        "missing workload import for borrow adapter"
    );
    Ok(out.finish())
}
