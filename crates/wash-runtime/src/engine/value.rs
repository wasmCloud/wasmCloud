//! Which types carry handles that are bound to one [`wasmtime::Store`].

use wasmtime::component::types::Type;

/// Whether `ty` contains a resource handle, on its own or as the payload of a
/// stream or future.
pub(crate) fn carries_resource(ty: &Type) -> bool {
    let nested = |ty: Type| carries_resource(&ty);
    match ty {
        Type::Own(_) | Type::Borrow(_) => true,
        Type::Stream(stream) => stream.ty().is_some_and(nested),
        Type::Future(future) => future.ty().is_some_and(nested),
        Type::List(list) => nested(list.ty()),
        Type::FixedLengthList(list) => nested(list.ty()),
        Type::Map(map) => nested(map.key()) || nested(map.value()),
        Type::Record(record) => record.fields().any(|field| nested(field.ty)),
        Type::Tuple(tuple) => tuple.types().any(nested),
        Type::Variant(variant) => variant.cases().any(|case| case.ty.is_some_and(nested)),
        Type::Option(option) => nested(option.ty()),
        Type::Result(result) => result.ok().is_some_and(nested) || result.err().is_some_and(nested),
        _ => false,
    }
}

pub(crate) fn carries_cross_store_handle(ty: &Type) -> bool {
    match ty {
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
        | Type::Enum(_)
        | Type::Flags(_) => false,
        Type::List(list) => carries_cross_store_handle(&list.ty()),
        Type::FixedLengthList(list) => carries_cross_store_handle(&list.ty()),
        Type::Map(map) => {
            carries_cross_store_handle(&map.key()) || carries_cross_store_handle(&map.value())
        }
        Type::Record(record) => record
            .fields()
            .any(|field| carries_cross_store_handle(&field.ty)),
        Type::Tuple(tuple) => tuple.types().any(|ty| carries_cross_store_handle(&ty)),
        Type::Variant(variant) => variant
            .cases()
            .any(|case| case.ty.as_ref().is_some_and(carries_cross_store_handle)),
        Type::Option(option) => carries_cross_store_handle(&option.ty()),
        Type::Result(result) => {
            result.ok().as_ref().is_some_and(carries_cross_store_handle)
                || result
                    .err()
                    .as_ref()
                    .is_some_and(carries_cross_store_handle)
        }
        Type::Own(_) | Type::Borrow(_) | Type::Future(_) | Type::Stream(_) | Type::ErrorContext => {
            true
        }
    }
}
