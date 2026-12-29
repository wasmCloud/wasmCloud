//! # WASI Blobstore Memory Plugin
//!
//! This module implements an in-memory blobstore plugin for the wasmCloud runtime,
//! providing the `wasi:blobstore@0.2.0-draft` interface for development and testing scenarios.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::SystemTime,
};

const WASI_BLOBSTORE_ID: &str = "wasi-blobstore";
use tokio::sync::RwLock;
use tracing::instrument;
use wasmtime::component::Resource;
use wasmtime_wasi::p2::{
    InputStream, OutputStream,
    pipe::{MemoryInputPipe, MemoryOutputPipe},
};

use super::clamp_range;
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
        world: "blobstore",
        imports: { default: async | trappable | tracing },
        with: {
            "wasi:io": ::wasmtime_wasi_io::bindings::wasi::io,
            "wasi:blobstore/container.container": String,
            "wasi:blobstore/container.stream-object-names": crate::plugin::wasi_blobstore::in_memory::StreamObjectNamesHandle,
            "wasi:blobstore/types.incoming-value": crate::plugin::wasi_blobstore::in_memory::IncomingValueHandle,
            "wasi:blobstore/types.outgoing-value": crate::plugin::wasi_blobstore::in_memory::OutgoingValueHandle,
        },
    });
}

use bindings::wasi::blobstore::{
    container::Error as ContainerError,
    types::{
        ContainerMetadata, ContainerName, Error as BlobstoreError, ObjectId, ObjectMetadata,
        ObjectName,
    },
};

/// Metadata for an object stored in memory
#[derive(Clone, Debug)]
pub struct ObjectData {
    pub name: String,
    pub container: String,
    pub data: Vec<u8>,
    pub created_at: u64,
}

/// In-memory container representation
#[derive(Clone, Debug)]
pub struct ContainerData {
    pub name: String,
    pub created_at: u64,
    pub objects: HashMap<String, ObjectData>,
}

/// Resource representation for an incoming value (data being read)
pub type IncomingValueHandle = Vec<u8>;

/// Resource representation for an outgoing value (data being written)
pub struct OutgoingValueHandle {
    pub pipe: MemoryOutputPipe,
    pub container_name: Option<String>,
    pub object_name: Option<String>,
}

/// Resource representation for streaming object names
#[derive(Debug)]
pub struct StreamObjectNamesHandle {
    pub objects: Vec<String>,
    pub position: usize,
}

/// Memory-based blobstore plugin
#[derive(Clone)]
pub struct InMemoryBlobstore {
    /// Storage for all containers, keyed by workload ID, then container name.
    /// Only bind adds a workload; a call still running after its workload
    /// unbound writes to a scratch map instead of recreating the entry.
    storage: Arc<RwLock<HashMap<String, HashMap<String, ContainerData>>>>,
    /// The maximum size for objects stored in the blobstore
    max_object_size: usize,
}

impl Default for InMemoryBlobstore {
    fn default() -> Self {
        Self::new(None)
    }
}

impl InMemoryBlobstore {
    pub fn new(max_object_size: Option<usize>) -> Self {
        Self {
            storage: Arc::new(RwLock::new(HashMap::new())),
            max_object_size: max_object_size.unwrap_or(1_000_000), // 1mb limit by default
        }
    }

    fn get_timestamp() -> u64 {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }
}

/// Copy an object between two containers of the same workload.
fn copy_within(
    containers: &mut HashMap<String, ContainerData>,
    src: &ObjectId,
    dest: ObjectId,
) -> Result<(), BlobstoreError> {
    let Some(src_container) = containers.get(&src.container) else {
        return Err(format!(
            "source container '{}' does not exist",
            src.container
        ));
    };
    let Some(src_object) = src_container.objects.get(&src.object) else {
        return Err(format!("source object '{}' does not exist", src.object));
    };

    let copied_object = ObjectData {
        name: dest.object.clone(),
        container: dest.container.clone(),
        data: src_object.data.clone(),
        created_at: InMemoryBlobstore::get_timestamp(),
    };

    let Some(dest_container) = containers.get_mut(&dest.container) else {
        return Err(format!(
            "destination container '{}' does not exist",
            dest.container
        ));
    };
    dest_container.objects.insert(dest.object, copied_object);

    Ok(())
}

// Implementation for the main blobstore interface
impl<'a> bindings::wasi::blobstore::blobstore::Host for ActiveCtx<'a> {
    #[instrument(name = "wasi.blobstore.create_container", skip(self))]
    async fn create_container(
        &mut self,
        name: ContainerName,
    ) -> wasmtime::Result<Result<Resource<String>, BlobstoreError>> {
        let plugin = self.try_get_plugin::<InMemoryBlobstore>(WASI_BLOBSTORE_ID)?;

        let mut storage = plugin.storage.write().await;
        let mut scratch = HashMap::new();
        let workload_storage = storage
            .get_mut(self.workload_id.as_ref())
            .unwrap_or(&mut scratch);

        if workload_storage.contains_key(&name) {
            return Ok(Err(format!("container '{name}' already exists")));
        }

        let container_data = ContainerData {
            name: name.clone(),
            created_at: InMemoryBlobstore::get_timestamp(),
            objects: HashMap::new(),
        };

        workload_storage.insert(name.clone(), container_data);
        let resource = self.table.push(name)?;
        Ok(Ok(resource))
    }

    #[instrument(name = "wasi.blobstore.get_container", skip(self))]
    async fn get_container(
        &mut self,
        name: ContainerName,
    ) -> wasmtime::Result<Result<Resource<String>, BlobstoreError>> {
        let plugin = self.try_get_plugin::<InMemoryBlobstore>(WASI_BLOBSTORE_ID)?;

        let storage = plugin.storage.read().await;
        let empty_map = HashMap::new();
        let workload_storage = storage
            .get(&self.workload_id.to_string())
            .unwrap_or(&empty_map);

        if !workload_storage.contains_key(&name) {
            return Ok(Err(format!("container '{name}' does not exist")));
        }

        let resource = self.table.push(name)?;
        Ok(Ok(resource))
    }

    #[instrument(name = "wasi.blobstore.delete_container", skip(self))]
    async fn delete_container(
        &mut self,
        name: ContainerName,
    ) -> wasmtime::Result<Result<(), BlobstoreError>> {
        let plugin = self.try_get_plugin::<InMemoryBlobstore>(WASI_BLOBSTORE_ID)?;

        let mut storage = plugin.storage.write().await;
        let mut scratch = HashMap::new();
        let workload_storage = storage
            .get_mut(self.workload_id.as_ref())
            .unwrap_or(&mut scratch);

        workload_storage.remove(&name);
        Ok(Ok(()))
    }

    #[instrument(name = "wasi.blobstore.container_exists", skip(self))]
    async fn container_exists(
        &mut self,
        name: ContainerName,
    ) -> wasmtime::Result<Result<bool, BlobstoreError>> {
        let plugin = self.try_get_plugin::<InMemoryBlobstore>(WASI_BLOBSTORE_ID)?;

        let storage = plugin.storage.read().await;
        let empty_map = HashMap::new();
        let workload_storage = storage
            .get(&self.workload_id.to_string())
            .unwrap_or(&empty_map);

        Ok(Ok(workload_storage.contains_key(&name)))
    }

    #[instrument(name = "wasi.blobstore.copy_object", skip(self))]
    async fn copy_object(
        &mut self,
        src: ObjectId,
        dest: ObjectId,
    ) -> wasmtime::Result<Result<(), BlobstoreError>> {
        let plugin = self.try_get_plugin::<InMemoryBlobstore>(WASI_BLOBSTORE_ID)?;

        let mut storage = plugin.storage.write().await;
        let mut scratch = HashMap::new();
        let workload_storage = storage
            .get_mut(self.workload_id.as_ref())
            .unwrap_or(&mut scratch);

        Ok(copy_within(workload_storage, &src, dest))
    }

    #[instrument(name = "wasi.blobstore.move_object", skip(self))]
    async fn move_object(
        &mut self,
        src: ObjectId,
        dest: ObjectId,
    ) -> wasmtime::Result<Result<(), BlobstoreError>> {
        let plugin = self.try_get_plugin::<InMemoryBlobstore>(WASI_BLOBSTORE_ID)?;

        // Copy and delete under one lock, so that no other call can write to the
        // source in between and lose its data
        let mut storage = plugin.storage.write().await;
        let mut scratch = HashMap::new();
        let workload_storage = storage
            .get_mut(self.workload_id.as_ref())
            .unwrap_or(&mut scratch);

        let onto_itself = src.container == dest.container && src.object == dest.object;

        // The copy also reports a missing source or destination
        if let Err(error) = copy_within(workload_storage, &src, dest) {
            return Ok(Err(error));
        }

        // When the source is the destination, deleting it would lose the object
        if !onto_itself && let Some(src_container) = workload_storage.get_mut(&src.container) {
            src_container.objects.remove(&src.object);
        }

        Ok(Ok(()))
    }
}

// Resource host trait implementations - these handle the lifecycle of each resource type
impl<'a> bindings::wasi::blobstore::container::HostContainer for ActiveCtx<'a> {
    async fn name(
        &mut self,
        container: Resource<String>,
    ) -> wasmtime::Result<Result<String, ContainerError>> {
        let container_name = self.table.get(&container)?;
        Ok(Ok(container_name.clone()))
    }

    async fn info(
        &mut self,
        container: Resource<String>,
    ) -> wasmtime::Result<Result<ContainerMetadata, ContainerError>> {
        let container_name = self.table.get(&container)?;

        let plugin = self.try_get_plugin::<InMemoryBlobstore>(WASI_BLOBSTORE_ID)?;

        let storage = plugin.storage.read().await;
        let empty_map = HashMap::new();
        let workload_storage = storage
            .get(&self.workload_id.to_string())
            .unwrap_or(&empty_map);

        match workload_storage.get(container_name) {
            Some(container_data) => Ok(Ok(ContainerMetadata {
                name: container_data.name.clone(),
                created_at: container_data.created_at,
            })),
            None => Ok(Err(format!("container '{container_name}' does not exist"))),
        }
    }

    #[instrument(name = "wasi.blobstore.get_data", skip(self, container))]
    async fn get_data(
        &mut self,
        container: Resource<String>,
        name: ObjectName,
        start: u64,
        end: u64,
    ) -> wasmtime::Result<Result<Resource<IncomingValueHandle>, ContainerError>> {
        let container_name = self.table.get(&container)?;

        tracing::debug!(
            container = container_name,
            object = name,
            start = start,
            end = end,
            workload_id = &*self.workload_id,
            "Getting object data from container"
        );

        let plugin = self.try_get_plugin::<InMemoryBlobstore>(WASI_BLOBSTORE_ID)?;

        let storage = plugin.storage.read().await;
        let empty_map = HashMap::new();
        let workload_storage = storage
            .get(&self.workload_id.to_string())
            .unwrap_or(&empty_map);

        match workload_storage.get(container_name) {
            Some(container_data) => match container_data.objects.get(&name) {
                Some(object_data) => {
                    let range = clamp_range(start, end, object_data.data.len());
                    let data_slice = object_data
                        .data
                        .get(range.clone())
                        .unwrap_or_default()
                        .to_vec();

                    tracing::debug!(
                        container = container_name,
                        object = name,
                        original_size = object_data.data.len(),
                        slice_size = data_slice.len(),
                        start_idx = range.start,
                        end_idx = range.end,
                        "Retrieved object data slice"
                    );

                    let resource = self.table.push(data_slice)?;
                    Ok(Ok(resource))
                }
                None => {
                    tracing::warn!(
                        container = container_name,
                        object = name,
                        "Object does not exist in container"
                    );
                    Ok(Err(format!("object '{name}' does not exist")))
                }
            },
            None => {
                tracing::warn!(
                    container = container_name,
                    workload_id = &*self.workload_id,
                    "Container does not exist for workload"
                );
                Ok(Err(format!("container '{container_name}' does not exist")))
            }
        }
    }

    #[instrument(name = "wasi.blobstore.write_data", skip(self, container, data))]
    async fn write_data(
        &mut self,
        container: Resource<String>,
        name: ObjectName,
        data: Resource<OutgoingValueHandle>,
    ) -> wasmtime::Result<Result<(), ContainerError>> {
        let container_name = self.table.get(&container)?.clone();

        tracing::debug!(
            container = container_name,
            object = name,
            workload_id = &*self.workload_id,
            "Initiating write_data for object"
        );

        let plugin = self.try_get_plugin::<InMemoryBlobstore>(WASI_BLOBSTORE_ID)?;

        // Verify the container exists
        let storage = plugin.storage.read().await;
        let empty_map = HashMap::new();
        let workload_storage = storage
            .get(&self.workload_id.to_string())
            .unwrap_or(&empty_map);

        if !workload_storage.contains_key(&container_name) {
            tracing::warn!(
                container = container_name,
                workload_id = &*self.workload_id,
                "Container does not exist for write_data"
            );
            return Ok(Err(format!("container '{container_name}' does not exist")));
        }
        drop(storage);

        // Store the container and object names - actual writing happens in finish()
        let outgoing_handle = self.table.get_mut(&data)?;
        outgoing_handle.container_name = Some(container_name.clone());
        outgoing_handle.object_name = Some(name.clone());

        tracing::debug!(
            container = container_name,
            object = name,
            "write_data setup complete, actual write will happen in finish()"
        );

        Ok(Ok(()))
    }

    #[instrument(name = "wasi.blobstore.list_objects", skip(self, container))]
    async fn list_objects(
        &mut self,
        container: Resource<String>,
    ) -> wasmtime::Result<Result<Resource<StreamObjectNamesHandle>, ContainerError>> {
        let container_name = self.table.get(&container)?;

        let plugin = self.try_get_plugin::<InMemoryBlobstore>(WASI_BLOBSTORE_ID)?;

        let storage = plugin.storage.read().await;
        let empty_map = HashMap::new();
        let workload_storage = storage
            .get(&self.workload_id.to_string())
            .unwrap_or(&empty_map);

        match workload_storage.get(container_name) {
            Some(container_data) => {
                let objects: Vec<String> = container_data.objects.keys().cloned().collect();
                let handle = StreamObjectNamesHandle {
                    objects,
                    position: 0,
                };
                let resource = self.table.push(handle)?;
                Ok(Ok(resource))
            }
            None => Ok(Err(format!("container '{container_name}' does not exist"))),
        }
    }

    #[instrument(name = "wasi.blobstore.delete_object", skip(self, container))]
    async fn delete_object(
        &mut self,
        container: Resource<String>,
        name: ObjectName,
    ) -> wasmtime::Result<Result<(), ContainerError>> {
        let container_name = self.table.get(&container)?;

        let plugin = self.try_get_plugin::<InMemoryBlobstore>(WASI_BLOBSTORE_ID)?;

        let mut storage = plugin.storage.write().await;
        let mut scratch = HashMap::new();
        let workload_storage = storage
            .get_mut(self.workload_id.as_ref())
            .unwrap_or(&mut scratch);

        match workload_storage.get_mut(container_name) {
            Some(container_data) => {
                container_data.objects.remove(&name);
                Ok(Ok(()))
            }
            None => Ok(Err(format!("container '{container_name}' does not exist"))),
        }
    }

    #[instrument(name = "wasi.blobstore.delete_objects", skip(self, container, names))]
    async fn delete_objects(
        &mut self,
        container: Resource<String>,
        names: Vec<ObjectName>,
    ) -> wasmtime::Result<Result<(), ContainerError>> {
        let container_name = self.table.get(&container)?;

        let plugin = self.try_get_plugin::<InMemoryBlobstore>(WASI_BLOBSTORE_ID)?;

        let mut storage = plugin.storage.write().await;
        let mut scratch = HashMap::new();
        let workload_storage = storage
            .get_mut(self.workload_id.as_ref())
            .unwrap_or(&mut scratch);

        match workload_storage.get_mut(container_name) {
            Some(container_data) => {
                for name in names {
                    container_data.objects.remove(&name);
                }
                Ok(Ok(()))
            }
            None => Ok(Err(format!("container '{container_name}' does not exist"))),
        }
    }

    #[instrument(name = "wasi.blobstore.has_object", skip(self, container))]
    async fn has_object(
        &mut self,
        container: Resource<String>,
        name: ObjectName,
    ) -> wasmtime::Result<Result<bool, ContainerError>> {
        let container_name = self.table.get(&container)?;

        let plugin = self.try_get_plugin::<InMemoryBlobstore>(WASI_BLOBSTORE_ID)?;

        let storage = plugin.storage.read().await;
        let empty_map = HashMap::new();
        let workload_storage = storage
            .get(&self.workload_id.to_string())
            .unwrap_or(&empty_map);

        match workload_storage.get(container_name) {
            Some(container_data) => Ok(Ok(container_data.objects.contains_key(&name))),
            None => Ok(Err(format!("container '{container_name}' does not exist"))),
        }
    }

    #[instrument(name = "wasi.blobstore.object_info", skip(self, container))]
    async fn object_info(
        &mut self,
        container: Resource<String>,
        name: ObjectName,
    ) -> wasmtime::Result<Result<ObjectMetadata, ContainerError>> {
        let container_name = self.table.get(&container)?;

        let plugin = self.try_get_plugin::<InMemoryBlobstore>(WASI_BLOBSTORE_ID)?;

        let storage = plugin.storage.read().await;
        let empty_map = HashMap::new();
        let workload_storage = storage
            .get(&self.workload_id.to_string())
            .unwrap_or(&empty_map);

        match workload_storage.get(container_name) {
            Some(container_data) => match container_data.objects.get(&name) {
                Some(object_data) => Ok(Ok(ObjectMetadata {
                    name: object_data.name.clone(),
                    container: object_data.container.clone(),
                    created_at: object_data.created_at,
                    size: object_data.data.len() as u64,
                })),
                None => Ok(Err(format!("object '{name}' does not exist"))),
            },
            None => Ok(Err(format!("container '{container_name}' does not exist"))),
        }
    }

    #[instrument(name = "wasi.blobstore.clear", skip(self, container))]
    async fn clear(
        &mut self,
        container: Resource<String>,
    ) -> wasmtime::Result<Result<(), ContainerError>> {
        let container_name = self.table.get(&container)?;

        let plugin = self.try_get_plugin::<InMemoryBlobstore>(WASI_BLOBSTORE_ID)?;

        let mut storage = plugin.storage.write().await;
        let mut scratch = HashMap::new();
        let workload_storage = storage
            .get_mut(self.workload_id.as_ref())
            .unwrap_or(&mut scratch);

        match workload_storage.get_mut(container_name) {
            Some(container_data) => {
                container_data.objects.clear();
                Ok(Ok(()))
            }
            None => Ok(Err(format!("container '{container_name}' does not exist"))),
        }
    }

    async fn drop(&mut self, rep: Resource<String>) -> wasmtime::Result<()> {
        // Container resource cleanup - resource table handles this automatically
        tracing::debug!(
            workload_id = &*self.workload_id,
            resource_id = ?rep,
            "Dropping container resource"
        );
        self.table.delete(rep)?;
        Ok(())
    }
}

impl<'a> bindings::wasi::blobstore::container::HostStreamObjectNames for ActiveCtx<'a> {
    async fn read_stream_object_names(
        &mut self,
        stream: Resource<StreamObjectNamesHandle>,
        len: u64,
    ) -> wasmtime::Result<Result<(Vec<ObjectName>, bool), ContainerError>> {
        let stream_handle = self.table.get_mut(&stream)?;

        let remaining = stream_handle
            .objects
            .len()
            .saturating_sub(stream_handle.position);
        let to_read = (len as usize).min(remaining);

        let mut objects = Vec::new();
        for i in 0..to_read {
            if let Some(obj_name) = stream_handle.objects.get(stream_handle.position + i) {
                objects.push(obj_name.clone());
            }
        }

        stream_handle.position += to_read;
        let is_end = stream_handle.position >= stream_handle.objects.len();

        Ok(Ok((objects, is_end)))
    }

    async fn skip_stream_object_names(
        &mut self,
        stream: Resource<StreamObjectNamesHandle>,
        num: u64,
    ) -> wasmtime::Result<Result<(u64, bool), ContainerError>> {
        let stream_handle = self.table.get_mut(&stream)?;

        let remaining = stream_handle
            .objects
            .len()
            .saturating_sub(stream_handle.position);
        let to_skip = (num as usize).min(remaining);

        stream_handle.position += to_skip;
        let is_end = stream_handle.position >= stream_handle.objects.len();

        Ok(Ok((to_skip as u64, is_end)))
    }

    async fn drop(&mut self, rep: Resource<StreamObjectNamesHandle>) -> wasmtime::Result<()> {
        // StreamObjectNames resource cleanup
        tracing::debug!(
            workload_id = &*self.workload_id,
            resource_id = ?rep,
            "Dropping StreamObjectNames resource"
        );
        self.table.delete(rep)?;
        Ok(())
    }
}

impl<'a> bindings::wasi::blobstore::types::HostOutgoingValue for ActiveCtx<'a> {
    #[instrument(name = "wasi.blobstore.new_outgoing_value", skip(self))]
    async fn new_outgoing_value(&mut self) -> wasmtime::Result<Resource<OutgoingValueHandle>> {
        tracing::debug!(
            workload_id = &*self.workload_id,
            "Creating new OutgoingValue"
        );

        let plugin = self.try_get_plugin::<InMemoryBlobstore>(WASI_BLOBSTORE_ID)?;

        let handle = OutgoingValueHandle {
            pipe: MemoryOutputPipe::new(plugin.max_object_size),
            container_name: None,
            object_name: None,
        };

        tracing::debug!(
            workload_id = &*self.workload_id,
            pipe_capacity = plugin.max_object_size,
            "Created OutgoingValueHandle with MemoryOutputPipe"
        );

        match self.table.push(handle) {
            Ok(resource) => {
                tracing::debug!(
                    workload_id = &*self.workload_id,
                    resource_id = ?resource,
                    "Successfully pushed OutgoingValueHandle to resource table"
                );
                Ok(resource)
            }
            Err(e) => {
                tracing::error!(
                    workload_id = &*self.workload_id,
                    error = ?e,
                    "Failed to push OutgoingValueHandle to resource table in new_outgoing_value"
                );
                Err(e.into())
            }
        }
    }

    #[instrument(name = "wasi.blobstore.outgoing_value_write_body", skip(self))]
    async fn outgoing_value_write_body(
        &mut self,
        outgoing_value: Resource<OutgoingValueHandle>,
    ) -> wasmtime::Result<Result<Resource<bindings::wasi::io0_2_1::streams::OutputStream>, ()>>
    {
        tracing::debug!(
            workload_id = &*self.workload_id,
            "outgoing_value_write_body called"
        );

        let workload = self.workload_id.clone();

        let handle = match self.table.get_mut(&outgoing_value) {
            Ok(h) => {
                tracing::debug!(
                    workload_id = &*workload,
                    "Successfully retrieved OutgoingValueHandle from table"
                );
                h
            }
            Err(e) => {
                tracing::error!(
                    workload_id = &*workload,
                    error = ?e,
                    "Failed to get OutgoingValueHandle from table"
                );
                return Err(e.into());
            }
        };

        tracing::debug!(
            workload_id = &*workload,
            "Creating boxed OutputStream from pipe"
        );

        // Return the pipe as the output stream - this is the same pipe that will be read in finish()
        let boxed: Box<dyn OutputStream> = Box::new(handle.pipe.clone());

        tracing::debug!(
            workload_id = &*self.workload_id,
            "Attempting to push OutputStream to resource table"
        );

        match self.table.push(boxed) {
            Ok(stream) => {
                tracing::debug!(
                    workload_id = &*self.workload_id,
                    stream_resource_id = ?stream,
                    "Successfully pushed OutputStream to resource table"
                );
                Ok(Ok(stream))
            }
            Err(e) => {
                tracing::error!(
                    workload_id = &*self.workload_id,
                    error = ?e,
                    error_type = std::any::type_name::<anyhow::Error>(),
                    "Failed to push OutputStream to resource table - this is likely the TryFromIntError source"
                );
                Err(e.into())
            }
        }
    }

    #[instrument(name = "wasi.blobstore.finish", skip(self))]
    async fn finish(
        &mut self,
        outgoing_value: Resource<OutgoingValueHandle>,
    ) -> wasmtime::Result<Result<(), BlobstoreError>> {
        tracing::debug!(
            workload_id = &*self.workload_id,
            "finish() called for OutgoingValue"
        );

        let handle = self.table.delete(outgoing_value)?;

        tracing::debug!(
            container_name = ?handle.container_name,
            object_name = ?handle.object_name,
            "Retrieved OutgoingValueHandle in finish()"
        );

        // If we have container and object names, perform the actual write
        if let (Some(container_name), Some(object_name)) =
            (&handle.container_name, &handle.object_name)
        {
            let plugin = self.try_get_plugin::<InMemoryBlobstore>(WASI_BLOBSTORE_ID)?;

            // Get the data from the pipe
            let data_bytes = handle.pipe.contents();

            tracing::debug!(
                container = container_name,
                object = object_name,
                pipe_data_size = data_bytes.len(),
                workload_id = self.workload_id.to_string(),
                "Retrieved data from pipe in finish()"
            );

            let mut storage = plugin.storage.write().await;
            let mut scratch = HashMap::new();
            let workload_storage = storage
                .get_mut(self.workload_id.as_ref())
                .unwrap_or(&mut scratch);

            match workload_storage.get_mut(container_name) {
                Some(container_data) => {
                    let object_data = ObjectData {
                        name: object_name.clone(),
                        container: container_name.clone(),
                        data: data_bytes.to_vec(),
                        created_at: InMemoryBlobstore::get_timestamp(),
                    };
                    container_data
                        .objects
                        .insert(object_name.clone(), object_data);

                    tracing::debug!(
                        container = container_name,
                        object = object_name,
                        size = data_bytes.len(),
                        "Stored object data to container"
                    );
                }
                None => {
                    tracing::error!(
                        container = container_name,
                        workload_id = &*self.workload_id,
                        "Container does not exist in finish()"
                    );
                    return Ok(Err(format!("container '{container_name}' does not exist")));
                }
            }
        } else {
            tracing::warn!(
                workload_id = &*self.workload_id,
                "finish() called without container/object names set"
            );
        }

        Ok(Ok(()))
    }

    async fn drop(&mut self, rep: Resource<OutgoingValueHandle>) -> wasmtime::Result<()> {
        tracing::debug!(
            workload_id = &*self.workload_id,
            resource_id = ?rep,
            "Dropping OutgoingValue resource"
        );
        match self.finish(rep).await {
            Ok(_) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

impl<'a> bindings::wasi::blobstore::types::HostIncomingValue for ActiveCtx<'a> {
    #[instrument(name = "wasi.blobstore.incoming_value_consume_sync", skip(self))]
    async fn incoming_value_consume_sync(
        &mut self,
        incoming_value: Resource<IncomingValueHandle>,
    ) -> wasmtime::Result<Result<Vec<u8>, BlobstoreError>> {
        let data = self.table.delete(incoming_value)?;

        tracing::debug!(
            workload_id = &*self.workload_id,
            data_size = data.len(),
            "incoming_value_consume_sync returning data"
        );

        Ok(Ok(data))
    }

    #[instrument(name = "wasi.blobstore.incoming_value_consume_async", skip(self))]
    async fn incoming_value_consume_async(
        &mut self,
        incoming_value: Resource<IncomingValueHandle>,
    ) -> wasmtime::Result<
        Result<Resource<bindings::wasi::blobstore::types::IncomingValueAsyncBody>, BlobstoreError>,
    > {
        let data = self.table.delete(incoming_value)?;

        tracing::debug!(
            workload_id = &*self.workload_id,
            data_size = data.len(),
            "incoming_value_consume_async creating MemoryInputPipe with data"
        );

        let stream: Box<dyn InputStream> = Box::new(MemoryInputPipe::new(data));
        let stream = self.table.push(stream)?;

        tracing::debug!(
            workload_id = &*self.workload_id,
            "incoming_value_consume_async created stream resource"
        );

        Ok(Ok(stream))
    }

    async fn size(
        &mut self,
        incoming_value: Resource<IncomingValueHandle>,
    ) -> wasmtime::Result<u64> {
        let data = self.table.get(&incoming_value)?;
        Ok(data.len() as u64)
    }

    async fn drop(&mut self, rep: Resource<IncomingValueHandle>) -> wasmtime::Result<()> {
        tracing::debug!(
            workload_id = &*self.workload_id,
            resource_id = ?rep,
            "Dropping IncomingValue resource"
        );
        self.table.delete(rep)?;
        Ok(())
    }
}

// Note: wasi:io interface implementations are handled automatically by wasmtime-wasi
// when setting up the Ctx during runtime initialization. The bindgen-generated
// traits are sealed and can only be implemented on &mut _T types.

// Implement the main types Host trait that combines all resource types
impl<'a> bindings::wasi::blobstore::types::Host for ActiveCtx<'a> {}

// Implement the main container Host trait that combines all resource types
impl<'a> bindings::wasi::blobstore::container::Host for ActiveCtx<'a> {}

#[async_trait::async_trait]
impl HostPlugin for InMemoryBlobstore {
    fn id(&self) -> &'static str {
        WASI_BLOBSTORE_ID
    }
    fn world(&self) -> WitWorld {
        WitWorld {
            imports: HashSet::from([WitInterface::from(
                "wasi:blobstore/blobstore,container,types@0.2.0-draft",
            )]),
            ..Default::default()
        }
    }

    async fn on_workload_item_bind<'a>(
        &self,
        component_handle: &mut WorkloadItem<'a>,
        interfaces: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        // Check if any of the interfaces are wasi:blobstore related
        if !interfaces.contains("wasi", "blobstore", &[]) {
            tracing::warn!(
                "WasiBlobstore plugin requested for non-wasi:blobstore interface(s): {:?}",
                interfaces
            );
            return Ok(());
        }

        // Add blobstore interfaces to the workload's linker
        // Note: wasi:io interfaces are already added by wasmtime_wasi::add_to_linker_async()
        // in the engine initialization, so we only need to add the blobstore-specific interfaces
        tracing::debug!(
            workload_id = component_handle.id(),
            "Adding blobstore interfaces to linker for workload"
        );
        let linker = component_handle.linker()?;

        bindings::wasi::blobstore::blobstore::add_to_linker::<_, SharedCtx>(
            linker,
            extract_active_ctx,
        )?;
        bindings::wasi::blobstore::container::add_to_linker::<_, SharedCtx>(
            linker,
            extract_active_ctx,
        )?;
        bindings::wasi::blobstore::types::add_to_linker::<_, SharedCtx>(
            linker,
            extract_active_ctx,
        )?;

        let id = component_handle.workload_id();

        // Initialize storage for this component (note: actual storage is per-store-context, this is just a placeholder)
        let mut storage = self.storage.write().await;
        storage.insert(id.to_string(), HashMap::new());

        tracing::debug!("WasiBlobstore plugin bound to workload '{id}'");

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

        tracing::debug!("WasiBlobstore plugin unbound from workload '{workload_id}'");

        Ok(())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use bindings::wasi::blobstore::{
        blobstore::Host as Blobstore,
        container::{HostContainer as Container, HostStreamObjectNames as Names},
        types::{HostIncomingValue as Incoming, HostOutgoingValue as Outgoing},
    };

    /// A context for `workload` with the empty storage that bind gives it.
    async fn context(store: &Arc<InMemoryBlobstore>, workload: &str) -> SharedCtx {
        store
            .storage
            .write()
            .await
            .insert(workload.to_string(), HashMap::new());
        let plugin: Arc<dyn HostPlugin + Send + Sync> = store.clone();

        SharedCtx::new(
            crate::engine::ctx::Ctx::builder(workload, "component")
                .with_plugins(HashMap::from([(WASI_BLOBSTORE_ID, plugin)]))
                .build(),
        )
    }

    fn borrow<T: 'static>(resource: &Resource<T>) -> Resource<T> {
        Resource::new_borrow(resource.rep())
    }

    fn object(container: &str, name: &str) -> ObjectId {
        ObjectId {
            container: container.into(),
            object: name.into(),
        }
    }

    async fn create(ctx: &mut ActiveCtx<'_>, container: &str) -> Resource<String> {
        Blobstore::create_container(ctx, container.into())
            .await
            .unwrap()
            .unwrap()
    }

    async fn write(
        ctx: &mut ActiveCtx<'_>,
        container: &Resource<String>,
        name: &str,
        data: &'static [u8],
    ) {
        let outgoing = Outgoing::new_outgoing_value(ctx).await.unwrap();
        let stream = Outgoing::outgoing_value_write_body(ctx, borrow(&outgoing))
            .await
            .unwrap()
            .unwrap();
        ctx.table
            .get_mut(&stream)
            .unwrap()
            .write(bytes::Bytes::from_static(data))
            .unwrap();
        ctx.table.delete(stream).unwrap();
        Container::write_data(ctx, borrow(container), name.into(), borrow(&outgoing))
            .await
            .unwrap()
            .unwrap();
        Outgoing::finish(ctx, outgoing).await.unwrap().unwrap();
    }

    async fn read_range(
        ctx: &mut ActiveCtx<'_>,
        container: &Resource<String>,
        name: &str,
        start: u64,
        end: u64,
    ) -> Result<Vec<u8>, ContainerError> {
        let incoming = Container::get_data(ctx, borrow(container), name.into(), start, end)
            .await
            .unwrap()?;
        Incoming::incoming_value_consume_sync(ctx, incoming)
            .await
            .unwrap()
    }

    async fn read(
        ctx: &mut ActiveCtx<'_>,
        container: &Resource<String>,
        name: &str,
    ) -> Result<Vec<u8>, ContainerError> {
        read_range(ctx, container, name, 0, u64::MAX).await
    }

    async fn has(ctx: &mut ActiveCtx<'_>, container: &Resource<String>, name: &str) -> bool {
        Container::has_object(ctx, borrow(container), name.into())
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn a_failed_move_keeps_the_source() {
        let store = Arc::new(InMemoryBlobstore::default());
        let mut shared = context(&store, "workload").await;
        let mut ctx = extract_active_ctx(&mut shared);
        let container = create(&mut ctx, "src").await;
        write(&mut ctx, &container, "data", b"abcdef").await;

        let moved =
            Blobstore::move_object(&mut ctx, object("src", "data"), object("missing", "data"))
                .await
                .unwrap();

        assert!(moved.is_err(), "the destination container does not exist");
        assert_eq!(read(&mut ctx, &container, "data").await.unwrap(), b"abcdef");
    }

    #[tokio::test]
    async fn moving_an_object_onto_itself_keeps_it() {
        let store = Arc::new(InMemoryBlobstore::default());
        let mut shared = context(&store, "workload").await;
        let mut ctx = extract_active_ctx(&mut shared);
        let container = create(&mut ctx, "src").await;
        write(&mut ctx, &container, "data", b"abcdef").await;

        Blobstore::move_object(&mut ctx, object("src", "data"), object("src", "data"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(read(&mut ctx, &container, "data").await.unwrap(), b"abcdef");

        for missing in [object("src", "missing"), object("missing", "data")] {
            let moved = Blobstore::move_object(&mut ctx, missing.clone(), missing.clone())
                .await
                .unwrap();
            assert!(moved.is_err(), "{missing:?} does not exist");
        }
    }

    #[tokio::test]
    async fn get_data_offsets_are_inclusive() {
        let store = Arc::new(InMemoryBlobstore::default());
        let mut shared = context(&store, "workload").await;
        let mut ctx = extract_active_ctx(&mut shared);
        let container = create(&mut ctx, "src").await;
        write(&mut ctx, &container, "data", b"abcdef").await;
        write(&mut ctx, &container, "empty", b"").await;

        let cases: [(&str, u64, u64, &[u8]); 8] = [
            ("data", 1, 3, b"bcd"),
            ("data", 0, 0, b"a"),
            ("data", 0, 5, b"abcdef"),
            ("data", 0, 6, b"abcdef"),
            ("data", 0, u64::MAX, b"abcdef"),
            ("data", 3, 1, b""),
            ("data", 99, 100, b""),
            ("empty", 0, 0, b""),
        ];
        for (name, start, end, expected) in cases {
            assert_eq!(
                read_range(&mut ctx, &container, name, start, end)
                    .await
                    .unwrap(),
                expected,
                "{name} ({start}, {end})"
            );
        }
    }

    #[tokio::test]
    async fn consuming_a_value_as_a_stream_releases_it() {
        let store = Arc::new(InMemoryBlobstore::default());
        let mut shared = context(&store, "workload").await;
        let mut ctx = extract_active_ctx(&mut shared);
        let container = create(&mut ctx, "src").await;
        write(&mut ctx, &container, "data", b"abcdef").await;

        let incoming = Container::get_data(&mut ctx, container, "data".into(), 1, 3)
            .await
            .unwrap()
            .unwrap();
        let consumed = borrow(&incoming);
        let stream = Incoming::incoming_value_consume_async(&mut ctx, incoming)
            .await
            .unwrap()
            .unwrap();

        assert!(ctx.table.get(&consumed).is_err());
        assert_eq!(
            &ctx.table.get_mut(&stream).unwrap().read(10).unwrap()[..],
            b"bcd"
        );
    }

    #[tokio::test]
    async fn objects_are_created_read_copied_moved_and_deleted() {
        let store = Arc::new(InMemoryBlobstore::default());
        let mut shared = context(&store, "workload").await;
        let mut ctx = extract_active_ctx(&mut shared);
        let source = create(&mut ctx, "source").await;
        let archive = create(&mut ctx, "archive").await;
        assert!(
            Blobstore::create_container(&mut ctx, "source".into())
                .await
                .unwrap()
                .is_err(),
            "the container already exists"
        );

        write(&mut ctx, &source, "data", b"first").await;
        let info = Container::object_info(&mut ctx, borrow(&source), "data".into())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (info.container.as_str(), info.name.as_str(), info.size),
            ("source", "data", 5)
        );
        assert!(info.created_at > 0);

        // A copy keeps its own data when the source is overwritten
        Blobstore::copy_object(
            &mut ctx,
            object("source", "data"),
            object("archive", "copied"),
        )
        .await
        .unwrap()
        .unwrap();
        write(&mut ctx, &source, "data", b"second").await;
        assert_eq!(read(&mut ctx, &source, "data").await.unwrap(), b"second");
        assert_eq!(read(&mut ctx, &archive, "copied").await.unwrap(), b"first");

        Blobstore::move_object(
            &mut ctx,
            object("source", "data"),
            object("archive", "moved"),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!has(&mut ctx, &source, "data").await);
        assert!(read(&mut ctx, &source, "data").await.is_err());
        assert_eq!(read(&mut ctx, &archive, "moved").await.unwrap(), b"second");

        Container::delete_object(&mut ctx, borrow(&archive), "copied".into())
            .await
            .unwrap()
            .unwrap();
        assert!(!has(&mut ctx, &archive, "copied").await);
        assert!(has(&mut ctx, &archive, "moved").await);

        Blobstore::delete_container(&mut ctx, "archive".into())
            .await
            .unwrap()
            .unwrap();
        for (name, exists) in [("source", true), ("archive", false)] {
            assert_eq!(
                Blobstore::container_exists(&mut ctx, name.into())
                    .await
                    .unwrap()
                    .unwrap(),
                exists,
                "{name}"
            );
        }
        assert!(read(&mut ctx, &archive, "moved").await.is_err());
    }

    #[tokio::test]
    async fn workloads_with_the_same_container_name_are_isolated() {
        let store = Arc::new(InMemoryBlobstore::default());
        let mut first_shared = context(&store, "workload-1").await;
        let mut second_shared = context(&store, "workload-2").await;
        let mut first = extract_active_ctx(&mut first_shared);
        let mut second = extract_active_ctx(&mut second_shared);

        let first_container = create(&mut first, "shared").await;
        write(&mut first, &first_container, "private", b"first").await;
        write(&mut first, &first_container, "same", b"first").await;
        assert!(
            !Blobstore::container_exists(&mut second, "shared".into())
                .await
                .unwrap()
                .unwrap()
        );
        assert!(
            Blobstore::get_container(&mut second, "shared".into())
                .await
                .unwrap()
                .is_err()
        );

        let second_container = create(&mut second, "shared").await;
        assert!(!has(&mut second, &second_container, "private").await);
        assert!(
            read(&mut second, &second_container, "private")
                .await
                .is_err()
        );
        assert!(
            Container::object_info(&mut second, borrow(&second_container), "private".into())
                .await
                .unwrap()
                .is_err()
        );
        let names = Container::list_objects(&mut second, borrow(&second_container))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            Names::read_stream_object_names(&mut second, names, 10)
                .await
                .unwrap()
                .unwrap(),
            (vec![], true)
        );
        for moving in [false, true] {
            let (src, dest) = (object("shared", "private"), object("shared", "stolen"));
            let result = if moving {
                Blobstore::move_object(&mut second, src, dest).await
            } else {
                Blobstore::copy_object(&mut second, src, dest).await
            };
            assert!(result.unwrap().is_err(), "moving={moving}");
        }

        write(&mut second, &second_container, "same", b"second").await;
        assert_eq!(
            read(&mut first, &first_container, "same").await.unwrap(),
            b"first"
        );
        assert_eq!(
            read(&mut second, &second_container, "same").await.unwrap(),
            b"second"
        );

        // Nothing the second workload moves or deletes reaches the first
        Blobstore::move_object(
            &mut second,
            object("shared", "same"),
            object("shared", "renamed"),
        )
        .await
        .unwrap()
        .unwrap();
        write(&mut second, &second_container, "private", b"second").await;
        write(&mut second, &second_container, "same", b"second").await;
        Container::delete_object(&mut second, borrow(&second_container), "same".into())
            .await
            .unwrap()
            .unwrap();
        Container::delete_objects(
            &mut second,
            borrow(&second_container),
            vec!["private".into()],
        )
        .await
        .unwrap()
        .unwrap();
        for (name, exists) in [("same", false), ("private", false), ("renamed", true)] {
            assert_eq!(
                has(&mut second, &second_container, name).await,
                exists,
                "{name}"
            );
        }
        Container::clear(&mut second, borrow(&second_container))
            .await
            .unwrap()
            .unwrap();
        assert!(!has(&mut second, &second_container, "renamed").await);
        Blobstore::delete_container(&mut second, "shared".into())
            .await
            .unwrap()
            .unwrap();
        assert!(
            Container::info(&mut second, second_container)
                .await
                .unwrap()
                .is_err()
        );
        for name in ["private", "same"] {
            assert_eq!(
                read(&mut first, &first_container, name).await.unwrap(),
                b"first",
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn writes_are_limited_to_the_max_object_size() {
        let cases = [
            ("custom", InMemoryBlobstore::new(Some(4)), 4),
            (
                "new without a limit",
                InMemoryBlobstore::new(None),
                1_000_000,
            ),
            ("default", InMemoryBlobstore::default(), 1_000_000),
        ];
        for (name, store, limit) in cases {
            let mut shared = context(&Arc::new(store), "workload").await;
            let mut ctx = extract_active_ctx(&mut shared);

            for (size, accepted) in [(limit, true), (limit + 1, false)] {
                let outgoing = Outgoing::new_outgoing_value(&mut ctx).await.unwrap();
                let stream = Outgoing::outgoing_value_write_body(&mut ctx, outgoing)
                    .await
                    .unwrap()
                    .unwrap();
                let written = ctx
                    .table
                    .get_mut(&stream)
                    .unwrap()
                    .write(vec![0; size].into());
                assert_eq!(
                    written.is_ok(),
                    accepted,
                    "{name}: {size} bytes: {written:?}"
                );
            }
        }
    }

    /// A call still running when its workload unbinds cannot bring the
    /// workload's storage back, since nothing would ever remove it again.
    #[tokio::test]
    async fn a_write_after_unbind_does_not_recreate_storage() {
        let blobstore = Arc::new(InMemoryBlobstore::default());
        let mut shared = context(&blobstore, "workload").await;
        let mut active = extract_active_ctx(&mut shared);

        let empty = HashSet::new();
        blobstore
            .on_workload_unbind("workload", WitInterfaces::new(&empty))
            .await
            .unwrap();

        Blobstore::create_container(&mut active, "container".to_string())
            .await
            .unwrap()
            .unwrap();
        assert!(blobstore.storage.read().await.is_empty());
    }
}
