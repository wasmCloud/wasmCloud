//! The component model requires a named resource when exporting a method.
//! An inline bag of exports has no naming scope, so use a component for WIT
//! interfaces with methods, statics or constructors.
use super::{Guard, Types, quoted};
use anyhow::{Context as _, Result, bail};
use std::fmt::Write;
use wasm_encoder::ComponentExportKind as Kind;
use wasmtime::component::{Type, types::ComponentItem};

pub(super) type Field<'a> = (&'a str, Kind, u32, ComponentItem);

fn constructor_result(types: &mut Types, ty: &Type, resource: &str) -> Result<String> {
    match ty {
        Type::Own(_) => Ok(format!("(own {resource})")),
        Type::Result(result) => {
            let error = result.err().map(|t| types.value(&t)).transpose()?;
            let error = error
                .map(|v| format!("(error {})", v.ty))
                .unwrap_or_default();
            Ok(format!("(result (own {resource}) {error})"))
        }
        _ => bail!("invalid resource constructor result"),
    }
}

pub(super) fn facade(fields: &[Field<'_>]) -> Result<Guard> {
    let mut types = Types {
        guarded: true,
        ..Default::default()
    };
    let mut imports = String::new();
    let mut exports = String::new();
    let mut resource_names = std::collections::BTreeMap::new();
    for (i, (name, _, _, item)) in fields.iter().enumerate() {
        let ty = match item {
            ComponentItem::Resource(resource) => {
                types.value(&Type::Own(*resource))?;
                let index = types
                    .resources
                    .iter()
                    .position(|r| r == resource)
                    .context("missing resource import")?;
                resource_names.insert(*name, format!("$public{i}"));
                format!("$resource{index}")
            }
            ComponentItem::Type(ty) => types.value(ty)?.ty,
            ComponentItem::ComponentFunc(_) => continue,
            _ => bail!("unsupported non-WIT item {name} in a resource interface"),
        };
        writeln!(exports, "(export $public{i} {} (type {ty}))", quoted(name))?;
    }

    for (i, (name, _, _, item)) in fields.iter().enumerate() {
        let ComponentItem::ComponentFunc(func) = item else {
            continue;
        };
        let flavor = if func.async_() { "async" } else { "" };
        let mut signature = flavor.to_owned();
        let mut public = signature.clone();
        let method = name
            .strip_prefix("[method]")
            .and_then(|n| n.split_once('.'))
            .map(|(r, _)| r);
        for (param, (label, ty)) in func.params().enumerate() {
            let ty = types.value(&ty)?.ty;
            let label = quoted(label);
            write!(signature, " (param {label} {ty})")?;
            if param == 0
                && let Some(resource) = method
            {
                let resource = resource_names
                    .get(resource)
                    .context("missing method resource export")?;
                write!(public, " (param {label} (borrow {resource}))")?;
            } else {
                write!(public, " (param {label} {ty})")?;
            }
        }
        if let Some(ty) = func.results().next() {
            let original = types.value(&ty)?.ty;
            write!(signature, " (result {original})")?;
            let result = if let Some(name) = name.strip_prefix("[constructor]") {
                constructor_result(
                    &mut types,
                    &ty,
                    resource_names
                        .get(name)
                        .context("missing constructor resource export")?,
                )?
            } else {
                original
            };
            write!(public, " (result {result})")?;
        }
        writeln!(imports, "(import \"func{i}\" (func $func{i} {signature}))")?;
        writeln!(
            exports,
            "(type $sig{i} (func {public})) (export {} (func $func{i}) (func (type $sig{i})))",
            quoted(name)
        )?;
    }
    Ok(Guard {
        bytes: wat::parse_str(format!(
            "(component {} {imports} {exports})",
            types.declarations
        ))?,
        resources: types.resources,
        named: types.named,
    })
}
