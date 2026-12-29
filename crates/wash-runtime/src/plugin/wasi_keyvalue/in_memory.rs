//! # WASI KeyValue Memory Plugin
//!
//! This module implements an in-memory keyvalue plugin for the wasmCloud runtime,
//! providing the `wasi:keyvalue@0.2.0-draft` interfaces for development and testing scenarios.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

const WASI_KEYVALUE_ID: &str = "wasi-keyvalue";
use tokio::sync::RwLock;
use tracing::instrument;
use wasmtime::component::Resource;

use crate::{
    engine::{
        ctx::{ActiveCtx, SharedCtx, extract_active_ctx},
        workload::WorkloadItem,
    },
    plugin::{HostPlugin, WitInterfaces},
    wit::{WitInterface, WitWorld},
};

mod bindings {
    wasmtime::component::bindgen!({
        world: "keyvalue",
        imports: { default: async | trappable | tracing },
        with: {
            "wasi:keyvalue/store.bucket": crate::plugin::wasi_keyvalue::in_memory::BucketHandle,
        },
    });
}

use bindings::wasi::keyvalue::store::{Error as StoreError, KeyResponse};

/// In-memory bucket representation
#[derive(Clone, Debug)]
pub struct BucketData {
    pub data: HashMap<String, Vec<u8>>,
}

/// Resource representation for a bucket (key-value store)
pub type BucketHandle = String;

/// Memory-based keyvalue plugin
#[derive(Clone, Default)]
pub struct InMemoryKeyValue {
    /// Storage for all buckets, keyed by workload ID, then bucket name. Only
    /// bind adds a workload; a call still running after its workload unbound
    /// writes to a scratch map instead of recreating the entry.
    storage: Arc<RwLock<HashMap<String, HashMap<String, BucketData>>>>,
}

impl InMemoryKeyValue {
    pub fn new() -> Self {
        Self {
            storage: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

// Implementation for the store interface
impl<'a> bindings::wasi::keyvalue::store::Host for ActiveCtx<'a> {
    #[instrument(name = "wasi.keyvalue.open", skip(self))]
    async fn open(
        &mut self,
        identifier: String,
    ) -> wasmtime::Result<Result<Resource<BucketHandle>, StoreError>> {
        let plugin = self.try_get_plugin::<InMemoryKeyValue>(WASI_KEYVALUE_ID)?;

        let mut storage = plugin.storage.write().await;
        let mut scratch = HashMap::new();
        let workload_storage = storage
            .get_mut(self.workload_id.as_ref())
            .unwrap_or(&mut scratch);

        // Create bucket if it doesn't exist
        if !workload_storage.contains_key(&identifier) {
            let bucket_data = BucketData {
                data: HashMap::new(),
            };
            workload_storage.insert(identifier.clone(), bucket_data);
        }

        let resource = self.table.push(identifier)?;
        Ok(Ok(resource))
    }
}

// Resource host trait implementations for bucket
impl<'a> bindings::wasi::keyvalue::store::HostBucket for ActiveCtx<'a> {
    #[instrument(name = "wasi.keyvalue.get", skip(self, bucket))]
    async fn get(
        &mut self,
        bucket: Resource<BucketHandle>,
        key: String,
    ) -> wasmtime::Result<Result<Option<Vec<u8>>, StoreError>> {
        let bucket_name = self.table.get(&bucket)?;

        let plugin = self.try_get_plugin::<InMemoryKeyValue>(WASI_KEYVALUE_ID)?;

        let storage = plugin.storage.read().await;
        let empty_map = HashMap::new();
        let workload_storage = storage
            .get(&self.workload_id.to_string())
            .unwrap_or(&empty_map);

        match workload_storage.get(bucket_name) {
            Some(bucket_data) => {
                let value = bucket_data.data.get(&key).cloned();
                Ok(Ok(value))
            }
            None => Ok(Err(StoreError::Other(format!(
                "bucket '{bucket_name}' does not exist"
            )))),
        }
    }

    #[instrument(name = "wasi.keyvalue.set", skip(self, bucket, value))]
    async fn set(
        &mut self,
        bucket: Resource<BucketHandle>,
        key: String,
        value: Vec<u8>,
    ) -> wasmtime::Result<Result<(), StoreError>> {
        let bucket_name = self.table.get(&bucket)?;

        let plugin = self.try_get_plugin::<InMemoryKeyValue>(WASI_KEYVALUE_ID)?;

        let mut storage = plugin.storage.write().await;
        let mut scratch = HashMap::new();
        let workload_storage = storage
            .get_mut(self.workload_id.as_ref())
            .unwrap_or(&mut scratch);

        match workload_storage.get_mut(bucket_name) {
            Some(bucket_data) => {
                bucket_data.data.insert(key, value);
                Ok(Ok(()))
            }
            None => Ok(Err(StoreError::Other(format!(
                "bucket '{bucket_name}' does not exist"
            )))),
        }
    }

    #[instrument(name = "wasi.keyvalue.delete", skip(self, bucket))]
    async fn delete(
        &mut self,
        bucket: Resource<BucketHandle>,
        key: String,
    ) -> wasmtime::Result<Result<(), StoreError>> {
        let bucket_name = self.table.get(&bucket)?;

        let plugin = self.try_get_plugin::<InMemoryKeyValue>(WASI_KEYVALUE_ID)?;

        let mut storage = plugin.storage.write().await;
        let mut scratch = HashMap::new();
        let workload_storage = storage
            .get_mut(self.workload_id.as_ref())
            .unwrap_or(&mut scratch);

        match workload_storage.get_mut(bucket_name) {
            Some(bucket_data) => {
                bucket_data.data.remove(&key);
                Ok(Ok(()))
            }
            None => Ok(Err(StoreError::Other(format!(
                "bucket '{bucket_name}' does not exist"
            )))),
        }
    }

    #[instrument(name = "wasi.keyvalue.exists", skip(self, bucket))]
    async fn exists(
        &mut self,
        bucket: Resource<BucketHandle>,
        key: String,
    ) -> wasmtime::Result<Result<bool, StoreError>> {
        let bucket_name = self.table.get(&bucket)?;

        let plugin = self.try_get_plugin::<InMemoryKeyValue>(WASI_KEYVALUE_ID)?;

        let storage = plugin.storage.read().await;
        let empty_map = HashMap::new();
        let workload_storage = storage
            .get(&self.workload_id.to_string())
            .unwrap_or(&empty_map);

        match workload_storage.get(bucket_name) {
            Some(bucket_data) => Ok(Ok(bucket_data.data.contains_key(&key))),
            None => Ok(Err(StoreError::Other(format!(
                "bucket '{bucket_name}' does not exist"
            )))),
        }
    }

    #[instrument(name = "wasi.keyvalue.list_keys", skip(self, bucket))]
    async fn list_keys(
        &mut self,
        bucket: Resource<BucketHandle>,
        cursor: Option<u64>,
    ) -> wasmtime::Result<Result<KeyResponse, StoreError>> {
        let bucket_name = self.table.get(&bucket)?;

        let plugin = self.try_get_plugin::<InMemoryKeyValue>(WASI_KEYVALUE_ID)?;

        let storage = plugin.storage.read().await;
        let empty_map = HashMap::new();
        let workload_storage = storage
            .get(&self.workload_id.to_string())
            .unwrap_or(&empty_map);

        match workload_storage.get(bucket_name) {
            Some(bucket_data) => {
                let mut keys: Vec<String> = bucket_data.data.keys().cloned().collect();
                keys.sort(); // Ensure consistent ordering

                // Simple cursor-based pagination - cursor is the index from previous page
                let start_index = cursor.unwrap_or(0) as usize;

                // Return up to 100 keys per page
                const PAGE_SIZE: usize = 100;
                let end_index = std::cmp::min(start_index.saturating_add(PAGE_SIZE), keys.len());
                let page_keys = keys
                    .get(start_index..end_index)
                    .unwrap_or_default()
                    .to_vec();

                // Set next cursor if there are more keys
                let next_cursor = if end_index < keys.len() {
                    Some(end_index as u64)
                } else {
                    None
                };

                Ok(Ok(KeyResponse {
                    keys: page_keys,
                    cursor: next_cursor,
                }))
            }
            None => Ok(Err(StoreError::Other(format!(
                "bucket '{bucket_name}' does not exist"
            )))),
        }
    }

    async fn drop(&mut self, rep: Resource<BucketHandle>) -> wasmtime::Result<()> {
        tracing::debug!(
            workload_id = self.workload_id.to_string(),
            resource_id = ?rep,
            "Dropping bucket resource"
        );
        self.table.delete(rep)?;
        Ok(())
    }
}

// Implementation for the atomics interface
impl<'a> bindings::wasi::keyvalue::atomics::Host for ActiveCtx<'a> {
    #[instrument(name = "wasi.keyvalue.increment", skip(self, bucket))]
    async fn increment(
        &mut self,
        bucket: Resource<BucketHandle>,
        key: String,
        delta: u64,
    ) -> wasmtime::Result<Result<u64, StoreError>> {
        let bucket_name = self.table.get(&bucket)?;

        let plugin = self.try_get_plugin::<InMemoryKeyValue>(WASI_KEYVALUE_ID)?;

        let mut storage = plugin.storage.write().await;
        let mut scratch = HashMap::new();
        let workload_storage = storage
            .get_mut(self.workload_id.as_ref())
            .unwrap_or(&mut scratch);

        match workload_storage.get_mut(bucket_name) {
            Some(bucket_data) => {
                // Get current value, treating missing key as 0
                let current_bytes = bucket_data.data.get(&key);
                let current_value = if let Some(bytes) = current_bytes {
                    // Try to parse as u64 from 8-byte array
                    if bytes.len() == 8 {
                        u64::from_le_bytes(bytes.clone().try_into().unwrap_or([0; 8]))
                    } else {
                        // Try to parse as string representation
                        String::from_utf8_lossy(bytes).parse::<u64>().unwrap_or(0)
                    }
                } else {
                    0
                };

                let new_value = current_value.saturating_add(delta);

                // Store as 8-byte little-endian representation
                bucket_data
                    .data
                    .insert(key, new_value.to_le_bytes().to_vec());

                Ok(Ok(new_value))
            }
            None => Ok(Err(StoreError::Other(format!(
                "bucket '{bucket_name}' does not exist"
            )))),
        }
    }
}

// Implementation for the batch interface
impl<'a> bindings::wasi::keyvalue::batch::Host for ActiveCtx<'a> {
    #[instrument(name = "wasi.keyvalue.get_many", skip(self, bucket, keys))]
    #[allow(clippy::type_complexity)]
    async fn get_many(
        &mut self,
        bucket: Resource<BucketHandle>,
        keys: Vec<String>,
    ) -> wasmtime::Result<Result<Vec<Option<(String, Vec<u8>)>>, StoreError>> {
        let bucket_name = self.table.get(&bucket)?;

        let plugin = self.try_get_plugin::<InMemoryKeyValue>(WASI_KEYVALUE_ID)?;

        let storage = plugin.storage.read().await;
        let empty_map = HashMap::new();
        let workload_storage = storage
            .get(&self.workload_id.to_string())
            .unwrap_or(&empty_map);

        match workload_storage.get(bucket_name) {
            Some(bucket_data) => {
                let results: Vec<Option<(String, Vec<u8>)>> = keys
                    .into_iter()
                    .map(|key| {
                        bucket_data
                            .data
                            .get(&key)
                            .cloned()
                            .map(|value| (key, value))
                    })
                    .collect();
                Ok(Ok(results))
            }
            None => Ok(Err(StoreError::Other(format!(
                "bucket '{bucket_name}' does not exist"
            )))),
        }
    }

    #[instrument(name = "wasi.keyvalue.set_many", skip(self, bucket, key_values))]
    async fn set_many(
        &mut self,
        bucket: Resource<BucketHandle>,
        key_values: Vec<(String, Vec<u8>)>,
    ) -> wasmtime::Result<Result<(), StoreError>> {
        let bucket_name = self.table.get(&bucket)?;

        let plugin = self.try_get_plugin::<InMemoryKeyValue>(WASI_KEYVALUE_ID)?;

        let mut storage = plugin.storage.write().await;
        let mut scratch = HashMap::new();
        let workload_storage = storage
            .get_mut(self.workload_id.as_ref())
            .unwrap_or(&mut scratch);

        match workload_storage.get_mut(bucket_name) {
            Some(bucket_data) => {
                for (key, value) in key_values {
                    bucket_data.data.insert(key, value);
                }
                Ok(Ok(()))
            }
            None => Ok(Err(StoreError::Other(format!(
                "bucket '{bucket_name}' does not exist"
            )))),
        }
    }

    #[instrument(name = "wasi.keyvalue.delete_many", skip(self, bucket, keys))]
    async fn delete_many(
        &mut self,
        bucket: Resource<BucketHandle>,
        keys: Vec<String>,
    ) -> wasmtime::Result<Result<(), StoreError>> {
        let bucket_name = self.table.get(&bucket)?;

        let plugin = self.try_get_plugin::<InMemoryKeyValue>(WASI_KEYVALUE_ID)?;

        let mut storage = plugin.storage.write().await;
        let mut scratch = HashMap::new();
        let workload_storage = storage
            .get_mut(self.workload_id.as_ref())
            .unwrap_or(&mut scratch);

        match workload_storage.get_mut(bucket_name) {
            Some(bucket_data) => {
                for key in keys {
                    bucket_data.data.remove(&key);
                }
                Ok(Ok(()))
            }
            None => Ok(Err(StoreError::Other(format!(
                "bucket '{bucket_name}' does not exist"
            )))),
        }
    }
}

#[async_trait::async_trait]
impl HostPlugin for InMemoryKeyValue {
    fn id(&self) -> &'static str {
        WASI_KEYVALUE_ID
    }

    fn world(&self) -> WitWorld {
        WitWorld {
            imports: HashSet::from([WitInterface::from(
                "wasi:keyvalue/store,atomics,batch@0.2.0-draft",
            )]),
            ..Default::default()
        }
    }

    async fn on_workload_item_bind<'a>(
        &self,
        component_handle: &mut WorkloadItem<'a>,
        interfaces: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        // Check if any of the interfaces are wasi:keyvalue related
        if !interfaces.contains("wasi", "keyvalue", &[]) {
            tracing::warn!(
                "WasiKeyvalue plugin requested for non-wasi:keyvalue interface(s): {:?}",
                interfaces
            );
            return Ok(());
        }

        tracing::debug!(
            workload_id = component_handle.id(),
            "Adding keyvalue interfaces to linker for workload"
        );
        let linker = component_handle.linker()?;

        bindings::wasi::keyvalue::store::add_to_linker::<_, SharedCtx>(linker, extract_active_ctx)?;
        bindings::wasi::keyvalue::atomics::add_to_linker::<_, SharedCtx>(
            linker,
            extract_active_ctx,
        )?;
        bindings::wasi::keyvalue::batch::add_to_linker::<_, SharedCtx>(linker, extract_active_ctx)?;

        let id = component_handle.workload_id();
        tracing::debug!(
            workload_id = id,
            "Successfully added keyvalue interfaces to linker for workload"
        );

        // Initialize storage for this workload
        let mut storage = self.storage.write().await;
        storage.insert(id.to_string(), HashMap::new());

        tracing::debug!("WasiKeyvalue plugin bound to workload '{id}'");

        Ok(())
    }

    async fn on_workload_unbind(
        &self,
        workload_id: &str,
        _interfaces: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        // Clean up storage for this workload
        let mut storage = self.storage.write().await;
        storage.remove(workload_id);

        tracing::debug!("WasiKeyvalue plugin unbound from workload '{workload_id}'");

        Ok(())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use bindings::wasi::keyvalue::{
        atomics::Host as Atomics,
        batch::Host as Batch,
        store::{Host, HostBucket},
    };

    /// A context for `workload` with the empty storage that bind gives it.
    async fn context(kv: &Arc<InMemoryKeyValue>, workload: &str) -> SharedCtx {
        kv.storage
            .write()
            .await
            .insert(workload.to_string(), HashMap::new());
        let plugin: Arc<dyn HostPlugin + Send + Sync> = kv.clone();

        SharedCtx::new(
            crate::engine::ctx::Ctx::builder(workload, "component")
                .with_plugins(HashMap::from([(WASI_KEYVALUE_ID, plugin)]))
                .build(),
        )
    }

    fn borrow(bucket: &Resource<BucketHandle>) -> Resource<BucketHandle> {
        Resource::new_borrow(bucket.rep())
    }

    async fn open(ctx: &mut ActiveCtx<'_>, name: &str) -> Resource<BucketHandle> {
        Host::open(ctx, name.into()).await.unwrap().unwrap()
    }

    async fn get(
        ctx: &mut ActiveCtx<'_>,
        bucket: &Resource<BucketHandle>,
        key: &str,
    ) -> Option<Vec<u8>> {
        HostBucket::get(ctx, borrow(bucket), key.into())
            .await
            .unwrap()
            .unwrap()
    }

    async fn set(
        ctx: &mut ActiveCtx<'_>,
        bucket: &Resource<BucketHandle>,
        key: &str,
        value: &[u8],
    ) {
        HostBucket::set(ctx, borrow(bucket), key.into(), value.to_vec())
            .await
            .unwrap()
            .unwrap();
    }

    async fn delete(ctx: &mut ActiveCtx<'_>, bucket: &Resource<BucketHandle>, key: &str) {
        HostBucket::delete(ctx, borrow(bucket), key.into())
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn values_are_set_read_and_deleted_per_bucket() {
        let kv = Arc::new(InMemoryKeyValue::new());
        let mut shared = context(&kv, "workload").await;
        let mut ctx = extract_active_ctx(&mut shared);
        let bucket = open(&mut ctx, "bucket-a").await;
        let other = open(&mut ctx, "bucket-b").await;
        assert_eq!(get(&mut ctx, &bucket, "key").await, None);

        set(&mut ctx, &bucket, "key", b"old").await;
        set(&mut ctx, &bucket, "key", b"a").await;
        assert_eq!(get(&mut ctx, &other, "key").await, None);
        set(&mut ctx, &other, "key", b"b").await;

        // Opening a bucket again keeps its data
        let reopened = open(&mut ctx, "bucket-a").await;
        assert_eq!(get(&mut ctx, &reopened, "key").await.unwrap(), b"a");
        assert_eq!(get(&mut ctx, &other, "key").await.unwrap(), b"b");

        delete(&mut ctx, &bucket, "key").await;
        assert_eq!(get(&mut ctx, &bucket, "key").await, None);
        assert_eq!(get(&mut ctx, &other, "key").await.unwrap(), b"b");
    }

    #[tokio::test]
    async fn keys_are_listed_in_pages() {
        let kv = Arc::new(InMemoryKeyValue::new());
        let mut shared = context(&kv, "workload").await;
        let mut ctx = extract_active_ctx(&mut shared);
        let bucket = open(&mut ctx, "bucket").await;
        for index in 0..101 {
            set(&mut ctx, &bucket, &format!("key-{index:03}"), b"").await;
        }

        let cases = [
            (None, 100, Some(100)),
            (Some(100), 1, None),
            (Some(101), 0, None),
            (Some(u64::MAX), 0, None),
        ];
        for (cursor, count, next) in cases {
            let page = HostBucket::list_keys(&mut ctx, borrow(&bucket), cursor)
                .await
                .unwrap()
                .unwrap();
            assert_eq!((page.keys.len(), page.cursor), (count, next), "{cursor:?}");
        }
    }

    #[tokio::test]
    async fn workloads_with_the_same_bucket_name_are_isolated() {
        let kv = Arc::new(InMemoryKeyValue::new());
        let mut first_shared = context(&kv, "workload-1").await;
        let mut second_shared = context(&kv, "workload-2").await;
        let mut first = extract_active_ctx(&mut first_shared);
        let mut second = extract_active_ctx(&mut second_shared);
        let first_bucket = open(&mut first, "shared").await;
        let second_bucket = open(&mut second, "shared").await;

        set(&mut first, &first_bucket, "key", b"first").await;
        assert_eq!(get(&mut second, &second_bucket, "key").await, None);
        assert!(
            !HostBucket::exists(&mut second, borrow(&second_bucket), "key".into())
                .await
                .unwrap()
                .unwrap()
        );
        assert!(
            HostBucket::list_keys(&mut second, borrow(&second_bucket), None)
                .await
                .unwrap()
                .unwrap()
                .keys
                .is_empty()
        );
        assert_eq!(
            Batch::get_many(&mut second, borrow(&second_bucket), vec!["key".into()])
                .await
                .unwrap()
                .unwrap(),
            [None]
        );

        set(&mut second, &second_bucket, "key", b"second").await;
        assert_eq!(
            get(&mut first, &first_bucket, "key").await.unwrap(),
            b"first"
        );
        assert_eq!(
            get(&mut second, &second_bucket, "key").await.unwrap(),
            b"second"
        );

        // Nothing the second workload writes or deletes reaches the first
        Atomics::increment(&mut second, borrow(&second_bucket), "count".into(), 1)
            .await
            .unwrap()
            .unwrap();
        Batch::set_many(
            &mut second,
            borrow(&second_bucket),
            vec![("batch".into(), b"second".to_vec())],
        )
        .await
        .unwrap()
        .unwrap();
        for key in ["count", "batch"] {
            assert_eq!(get(&mut first, &first_bucket, key).await, None, "{key}");
        }
        assert_eq!(
            get(&mut second, &second_bucket, "count").await.unwrap(),
            1u64.to_le_bytes()
        );
        assert_eq!(
            get(&mut second, &second_bucket, "batch").await.unwrap(),
            b"second"
        );
        delete(&mut second, &second_bucket, "key").await;
        assert_eq!(get(&mut second, &second_bucket, "key").await, None);
        set(&mut second, &second_bucket, "key", b"second").await;
        Batch::delete_many(&mut second, borrow(&second_bucket), vec!["key".into()])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(get(&mut second, &second_bucket, "key").await, None);
        assert_eq!(
            get(&mut first, &first_bucket, "key").await.unwrap(),
            b"first"
        );
    }

    /// A call still running when its workload unbinds cannot bring the
    /// workload's storage back, since nothing would ever remove it again.
    #[tokio::test]
    async fn a_write_after_unbind_does_not_recreate_storage() {
        let kv = Arc::new(InMemoryKeyValue::new());
        let mut shared = context(&kv, "workload").await;
        let mut active = extract_active_ctx(&mut shared);
        let bucket = open(&mut active, "bucket").await;

        let empty = HashSet::new();
        kv.on_workload_unbind("workload", WitInterfaces::new(&empty))
            .await
            .unwrap();

        let set = HostBucket::set(&mut active, bucket, "key".to_string(), b"value".to_vec())
            .await
            .unwrap();
        assert!(set.is_err(), "the bucket went with its workload");
        open(&mut active, "other").await;
        assert!(kv.storage.read().await.is_empty());
    }
}
