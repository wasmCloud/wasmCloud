//! Bind each codec's resource imports to the enclosing component's nominal types.

use anyhow::{Context, Result, ensure};
use std::collections::HashMap;
use wasm_encoder::{
    Alias, ComponentAliasSection, ComponentExportKind, ComponentExportSection,
    ComponentInstanceSection, ComponentSection, ComponentSectionId, RawSection,
};
use wasmparser::{ComponentExternalKind as Kind, Parser, Payload, Validator, WasmFeatures};
use wasmtime::component::{Component, ResourceType, Type, types::ComponentItem};

#[derive(Clone)]
struct Binding {
    import: bool,
    path: Option<String>,
    name: String,
    resource: ResourceType,
}

#[derive(Default)]
struct Interface {
    bindings: Vec<Binding>,
    ports: Vec<(bool, Type)>,
}

impl Interface {
    fn visit(&mut self, ty: Type) {
        let (stream, payload) = match ty {
            Type::Stream(s) => (true, s.ty()),
            Type::Future(f) => (false, f.ty()),
            Type::List(l) => return self.visit(l.ty()),
            Type::FixedLengthList(l) => return self.visit(l.ty()),
            Type::Option(o) => return self.visit(o.ty()),
            Type::Map(m) => {
                self.visit(m.key());
                return self.visit(m.value());
            }
            Type::Tuple(t) => return t.types().for_each(|t| self.visit(t)),
            Type::Record(r) => return r.fields().for_each(|f| self.visit(f.ty)),
            Type::Variant(v) => return v.cases().filter_map(|c| c.ty).for_each(|t| self.visit(t)),
            Type::Result(r) => {
                return r
                    .ok()
                    .into_iter()
                    .chain(r.err())
                    .for_each(|t| self.visit(t));
            }
            _ => return,
        };
        let Some(payload) = payload else { return };
        if matches!(
            payload,
            Type::Bool
                | Type::S8
                | Type::U8
                | Type::S16
                | Type::U16
                | Type::S32
                | Type::U32
                | Type::S64
                | Type::U64
                | Type::Float32
                | Type::Float64
                | Type::Char
                | Type::String
                | Type::ErrorContext
        ) || self
            .ports
            .iter()
            .any(|(s, t)| *s == stream && super::same_payload(t, &payload))
        {
            return;
        }
        self.ports.push((stream, payload.clone()));
        self.visit(payload);
    }

    fn item(&mut self, import: bool, path: Option<&str>, name: &str, item: ComponentItem) {
        match item {
            ComponentItem::Resource(resource) => self.bindings.push(Binding {
                import,
                path: path.map(str::to_owned),
                name: name.into(),
                resource,
            }),
            ComponentItem::ComponentFunc(f) => {
                f.params()
                    .map(|(_, t)| t)
                    .chain(f.results())
                    .for_each(|t| self.visit(t));
            }
            _ => {}
        }
    }

    fn collect(component: &Component, include_import: impl Fn(&str) -> bool) -> Self {
        let engine = component.engine();
        let world = component.component_type();
        let mut result = Self::default();
        for (import, (name, item)) in world
            .imports(engine)
            .map(|v| (true, v))
            .chain(world.exports(engine).map(|v| (false, v)))
        {
            if !import && is_codec_export(name) {
                continue;
            }
            let include_functions = !import || include_import(name);
            match item.ty {
                ComponentItem::ComponentInstance(i) => {
                    for (field, item) in i.exports(engine) {
                        if include_functions || matches!(item.ty, ComponentItem::Resource(_)) {
                            result.item(import, Some(name), field, item.ty)
                        }
                    }
                }
                item if include_functions || matches!(item, ComponentItem::Resource(_)) => {
                    result.item(import, None, name, item)
                }
                _ => {}
            }
        }
        result
    }
}

const PREFIX: &str = "wasmcloud-payload-codec";

pub(crate) fn is_codec_export(name: &str) -> bool {
    name.strip_prefix(PREFIX)
        .is_some_and(|suffix| suffix.parse::<usize>().is_ok())
}

pub(crate) fn attach(
    component: &Component,
    bytes: &[u8],
    include_import: impl Fn(&str) -> bool,
) -> Result<Option<Vec<u8>>> {
    let iface = Interface::collect(component, include_import);
    if iface.ports.is_empty() {
        return Ok(None);
    }
    let types = Validator::new_with_features(WasmFeatures::all()).validate_all(bytes)?;
    let types = types.as_ref();
    let mut imports = HashMap::new();
    let mut exports = HashMap::new();
    let mut depth = 0;
    let mut root_types = 0;
    let mut root_instances = 0;
    for part in Parser::new(0).parse_all(bytes) {
        match part? {
            Payload::ModuleSection { .. } | Payload::ComponentSection { .. } => depth += 1,
            Payload::End(_) if depth > 0 => depth -= 1,
            Payload::ComponentTypeSection(s) if depth == 0 => root_types += s.count(),
            Payload::ComponentInstanceSection(s) if depth == 0 => root_instances += s.count(),
            Payload::ComponentAliasSection(s) if depth == 0 => {
                for item in s {
                    match item? {
                        wasmparser::ComponentAlias::Outer {
                            kind: wasmparser::ComponentOuterAliasKind::Type,
                            ..
                        }
                        | wasmparser::ComponentAlias::InstanceExport {
                            kind: Kind::Type, ..
                        } => root_types += 1,
                        wasmparser::ComponentAlias::InstanceExport {
                            kind: Kind::Instance,
                            ..
                        } => root_instances += 1,
                        _ => {}
                    }
                }
            }
            Payload::ComponentImportSection(s) if depth == 0 => {
                for item in s {
                    let item = item?;
                    let kind = item.ty.kind();
                    let index = match kind {
                        Kind::Type => &mut root_types,
                        Kind::Instance => &mut root_instances,
                        _ => continue,
                    };
                    imports.insert(item.name.name, (kind, *index));
                    *index += 1;
                }
            }
            Payload::ComponentExportSection(s) if depth == 0 => {
                for item in s {
                    let item = item?;
                    exports.insert(item.name.name, (item.kind, item.index));
                    match item.kind {
                        Kind::Type => root_types += 1,
                        Kind::Instance => root_instances += 1,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = bytes.to_vec();
    let mut next_type = types.component_type_count();
    let mut next_instance = types.component_instance_count();
    let first_component = types.component_count();
    for (index, (stream, ty)) in iface.ports.iter().enumerate() {
        let name = format!("{PREFIX}{index}");
        ensure!(
            !exports.contains_key(name.as_str()),
            "component uses reserved codec export {name}"
        );
        let guest = super::generate(ty, *stream)?;
        let mut aliases = ComponentAliasSection::new();
        let mut args = Vec::new();
        for (i, resource) in guest.resources.iter().enumerate() {
            let binding = iface
                .bindings
                .iter()
                .find(|b| b.resource == *resource)
                .context("missing nominal resource binding for payload")?;
            let roots = if binding.import { &imports } else { &exports };
            let idx = if let Some(path) = &binding.path {
                let &(Kind::Instance, instance) = roots
                    .get(path.as_str())
                    .context("missing payload resource interface")?
                else {
                    anyhow::bail!("payload resource interface has wrong kind")
                };
                let idx = next_type;
                aliases.alias(Alias::InstanceExport {
                    instance,
                    kind: ComponentExportKind::Type,
                    name: &binding.name,
                });
                next_type += 1;
                idx
            } else {
                let &(Kind::Type, idx) = roots
                    .get(binding.name.as_str())
                    .context("missing payload resource export")?
                else {
                    anyhow::bail!("payload resource export has wrong kind")
                };
                idx
            };
            args.push((format!("resource{i}"), ComponentExportKind::Type, idx));
        }
        if !aliases.is_empty() {
            aliases.append_to_component(&mut out)
        }
        RawSection {
            id: ComponentSectionId::Component.into(),
            data: &guest.bytes,
        }
        .append_to_component(&mut out);
        ComponentInstanceSection::new()
            .instantiate(
                first_component + u32::try_from(index)?,
                args.iter().map(|(n, k, i)| (n.as_str(), *k, *i)),
            )
            .append_to_component(&mut out);
        ComponentExportSection::new()
            .export(&name, ComponentExportKind::Instance, next_instance, None)
            .append_to_component(&mut out);
        next_instance += 2;
    }
    Ok(Some(out))
}

pub(crate) fn interface(index: usize) -> String {
    format!("{PREFIX}{index}")
}
