//! Specialize only imports served by another workload item. A canonical
//! synchronous lowering has the same core ABI for an async-typed import, but
//! Wasmtime can release the caller's store while that import waits.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use wasm_encoder::{
    Component, ComponentImportSection, ComponentSectionId, ComponentTypeRef, ComponentTypeSection,
    InstanceType, RawSection,
    reencode::{Error, Reencode, ReencodeComponent, component_utils},
};
use wasmparser::{
    Chunk, ComponentAlias, ComponentExternalKind, ComponentOuterAliasKind, ComponentType,
    InstanceTypeDeclaration, Parser, Payload,
};

pub(super) type Routes = BTreeMap<String, BTreeSet<String>>;

struct Specialize<'a> {
    routes: &'a Routes,
    // Each extra type goes directly after its prototype. Original type indexes
    // before it and references inside nested scopes keep their old meanings.
    prototypes: BTreeMap<u32, Vec<&'a str>>,
    shifts: BTreeMap<u32, u32>,
    depth: u32,
    next_type: u32,
    replacements: BTreeMap<&'a str, u32>,
}

fn defines_type(alias: &ComponentAlias<'_>) -> bool {
    matches!(
        alias,
        ComponentAlias::InstanceExport {
            kind: ComponentExternalKind::Type,
            ..
        } | ComponentAlias::Outer {
            kind: ComponentOuterAliasKind::Type,
            ..
        }
    )
}

pub(super) fn rewrite(bytes: &[u8], routes: &Routes) -> Result<Vec<u8>> {
    let mut prototypes = BTreeMap::<u32, Vec<&str>>::new();
    let mut parser = Parser::new(0);
    let mut rest = bytes;
    while !rest.is_empty() {
        let Chunk::Parsed { consumed, payload } = parser.parse(rest, true)? else {
            anyhow::bail!("incomplete component");
        };
        rest = rest
            .get(consumed..)
            .context("component section exceeds input length")?;
        match payload {
            Payload::ModuleSection {
                unchecked_range, ..
            }
            | Payload::ComponentSection {
                unchecked_range, ..
            } => {
                rest = bytes
                    .get(usize::try_from(unchecked_range.end)?..)
                    .context("nested section exceeds input length")?;
            }
            Payload::ComponentImportSection(imports) => {
                for import in imports {
                    let import = import?;
                    if let wasmparser::ComponentTypeRef::Instance(ty) = import.ty
                        && let Some((name, _)) = routes.get_key_value(import.name.name)
                    {
                        prototypes.entry(ty).or_default().push(name);
                    }
                }
            }
            _ => {}
        }
    }
    let mut shifts = BTreeMap::new();
    let mut added = 0u32;
    for (&index, names) in &prototypes {
        added += u32::try_from(names.len())?;
        shifts.insert(index, added);
    }
    let mut pass = Specialize {
        shifts,
        routes,
        prototypes,
        depth: 0,
        next_type: 0,
        replacements: BTreeMap::new(),
    };
    let mut component = Component::new();
    pass.parse_component(&mut component, Parser::new(0), bytes)?;
    anyhow::ensure!(
        pass.replacements.len() == routes.len(),
        "linked async import has no instance type definition"
    );
    Ok(component.finish())
}

impl Specialize<'_> {
    fn root_index(&self, original: u32) -> u32 {
        original
            + self
                .shifts
                .range(..original)
                .next_back()
                .map_or(0, |(_, shift)| *shift)
    }

    fn instance(
        &mut self,
        decls: &[InstanceTypeDeclaration<'_>],
        fields: &BTreeSet<String>,
    ) -> Result<InstanceType> {
        self.push_depth();
        let mut instance = InstanceType::new();
        let mut functions = BTreeMap::new();
        let mut deferred = Vec::new();
        for decl in decls {
            match decl {
                InstanceTypeDeclaration::Type(ComponentType::Func(f)) => {
                    functions.insert(instance.type_count(), f);
                }
                InstanceTypeDeclaration::Export {
                    name,
                    ty: wasmparser::ComponentTypeRef::Func(i),
                } if fields.contains(name.name) => {
                    deferred.push((name, i));
                    continue;
                }
                _ => {}
            }
            self.parse_component_instance_type_declaration(&mut instance, decl.clone())?;
        }
        anyhow::ensure!(
            deferred.len() == fields.len(),
            "linked function missing from instance type"
        );
        for (name, index) in deferred {
            let mut ty = (*functions
                .get(index)
                .context("linked function has no local type definition")?)
            .clone();
            ty.async_ = true;
            let index = instance.type_count();
            self.parse_component_func_type(instance.ty().function(), ty)?;
            instance.export(*name, ComponentTypeRef::Func(index));
        }
        self.pop_depth();
        Ok(instance)
    }
}

impl Reencode for Specialize<'_> {
    type Error = std::io::Error;
}

impl ReencodeComponent for Specialize<'_> {
    fn push_depth(&mut self) {
        self.depth += 1;
    }
    fn pop_depth(&mut self) {
        self.depth -= 1;
    }

    fn component_type_index(&mut self, index: u32) -> u32 {
        if self.depth == 0 {
            self.root_index(index)
        } else {
            index
        }
    }

    fn outer_component_type_index(&mut self, count: u32, index: u32) -> u32 {
        if count == self.depth {
            self.root_index(index)
        } else {
            index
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
        if self.depth == 0 {
            match &payload {
                Payload::ComponentAliasSection(s) => {
                    for a in s.clone() {
                        self.next_type += u32::from(defines_type(&a?));
                    }
                }
                Payload::ComponentExportSection(s) => {
                    for e in s.clone() {
                        self.next_type += u32::from(e?.kind == ComponentExternalKind::Type);
                    }
                }
                _ => {}
            }
        }
        component_utils::parse_component_payload(self, out, payload, bytes)
    }

    fn parse_component_type_section(
        &mut self,
        out: &mut ComponentTypeSection,
        section: wasmparser::ComponentTypeSectionReader<'_>,
    ) -> Result<(), Error<Self::Error>> {
        if self.depth != 0 {
            return component_utils::parse_component_type_section(self, out, section);
        }
        for ty in section {
            let index = self.next_type;
            self.next_type += 1;
            let ty = ty?;
            if let Some(names) = self.prototypes.get(&index).cloned() {
                let ComponentType::Instance(decls) = &ty else {
                    return Err(Error::UserError(std::io::Error::other(format!(
                        "expected instance type at {index}"
                    ))));
                };
                self.parse_component_type(out.ty(), ty.clone())?;
                for (offset, name) in names.into_iter().enumerate() {
                    let new = self.root_index(index) + 1 + offset as u32;
                    let instance = self
                        .instance(decls, &self.routes[name])
                        .map_err(|e| Error::UserError(std::io::Error::other(e)))?;
                    out.instance(&instance);
                    self.replacements.insert(name, new);
                }
            } else {
                self.parse_component_type(out.ty(), ty)?;
            }
        }
        Ok(())
    }

    fn parse_component_import_section(
        &mut self,
        out: &mut ComponentImportSection,
        imports: wasmparser::ComponentImportSectionReader<'_>,
    ) -> Result<(), Error<Self::Error>> {
        if self.depth != 0 {
            return component_utils::parse_component_import_section(self, out, imports);
        }
        for import in imports {
            let import = import?;
            let ty = if let Some(index) = self.replacements.get(import.name.name) {
                ComponentTypeRef::Instance(*index)
            } else {
                self.component_type_ref(import.ty)?
            };
            self.next_type += u32::from(import.ty.kind() == ComponentExternalKind::Type);
            out.import(import.name, ty);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasmtime::component::types::ComponentItem;

    #[test]
    fn shared_import_types_keep_native_calls_synchronous() -> Result<()> {
        let input = wat::parse_str(
            r#"(component
            (type $i (instance
                (type $s (stream u32))
                (type $t (func (param "s" $s)))
                (export "take" (func (type $t)))))
            (import "native" (instance (type $i)))
            (import "linked" (instance (type $i)))
            (type $plain (func))
            (component
                (alias outer 1 $plain (type $outer))
                (import "f" (func (type $outer))))
            (import "plain" (func (type $plain))))"#,
        )?;
        let mut config = wasmtime::Config::new();
        config.wasm_component_model_async(true);
        let engine = wasmtime::Engine::new(&config)?;
        let routes = [("linked".into(), ["take".into()].into())].into();
        let component = wasmtime::component::Component::new(&engine, rewrite(&input, &routes)?)?;
        let world = component.component_type();
        for (name, expected) in [("native", false), ("linked", true)] {
            let ComponentItem::ComponentInstance(instance) =
                world.get_import(&engine, name).unwrap().ty
            else {
                panic!("expected instance")
            };
            let ComponentItem::ComponentFunc(func) =
                instance.get_export(&engine, "take").unwrap().ty
            else {
                panic!("expected function")
            };
            assert_eq!(func.async_(), expected);
        }
        Ok(())
    }
}
