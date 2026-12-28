//! # WASI Webgpu Plugin
//!
//! This module implements a webgpu plugin for the wasmCloud runtime,
//! providing the `wasi:webgpu@0.0.1` interfaces.

use std::{collections::HashSet, sync::Arc};

use anyhow::Context as _;
use wasi_webgpu_wasmtime::reexports::{wgpu_core, wgpu_types};

pub(crate) const WASI_WEBGPU_ID: &str = "wasi-webgpu";

use crate::{
    engine::{ctx::SharedCtx, workload::WorkloadItem},
    plugin::{HostPlugin, WitInterfaces},
    wit::{WitInterface, WitWorld},
};

/// Webgpu plugin
#[derive(Clone)]
pub struct WebGpu {
    pub gpu: Arc<wgpu_core::instance::Instance>,
    /// Wakes the background thread that polls `gpu` so guest calls waiting on
    /// wgpu callbacks (e.g. buffer mapping) complete. The thread exits once
    /// every clone of this notifier is dropped.
    poll_notifier: wasi_webgpu_wasmtime::MpscPollNotifier,
    options: wasi_webgpu_wasmtime::WasiWebGpuOptions,
}

/// Backend options for the WasiWebGpu plugin
#[derive(Clone, Copy)]
pub enum WebGpuBackend {
    /// Backend with all available features
    All,
    /// Noop backend for testing purposes. It does not perform any real GPU operations.
    Noop,
}

impl WebGpu {
    pub fn new(backend: WebGpuBackend) -> anyhow::Result<Self> {
        let (backends, backend_options) = match backend {
            WebGpuBackend::All => (
                wgpu_types::Backends::all(),
                wgpu_types::BackendOptions::default(),
            ),
            WebGpuBackend::Noop => (
                wgpu_types::Backends::NOOP,
                wgpu_types::BackendOptions {
                    noop: wgpu_types::NoopBackendOptions::enabled(),
                    ..Default::default()
                },
            ),
        };

        let gpu = wgpu_core::instance::Instance::new(
            "webgpu",
            wgpu_types::InstanceDescriptor {
                backends,
                backend_options,
                // Strict compliance is required by `WasiWebGpuCtx::instance`.
                flags: wgpu_types::InstanceFlags::from_build_config()
                    | wgpu_types::InstanceFlags::STRICT_WEBGPU_COMPLIANCE,
                memory_budget_thresholds: Default::default(),
                display: None,
            },
            None,
        );

        let (poll_notifier, _poll_thread) =
            wasi_webgpu_wasmtime::spawn_poll_devices_thread(gpu.clone(), Default::default())
                .context("failed to spawn wasi-webgpu device polling thread")?;

        Ok(Self {
            gpu,
            poll_notifier,
            options: Default::default(),
        })
    }
}

impl wasi_webgpu_wasmtime::WasiWebGpuCtxView for SharedCtx {
    fn webgpu_ctx(&mut self) -> wasi_webgpu_wasmtime::WasiWebGpuCtx<'_> {
        let plugin = self.active_ctx.get_plugin_ref::<WebGpu>(WASI_WEBGPU_ID);
        wasi_webgpu_wasmtime::WasiWebGpuCtx {
            instance: &plugin.gpu,
            poll_notifier: &plugin.poll_notifier,
            table: &mut self.table,
            options: &plugin.options,
        }
    }
}

#[async_trait::async_trait]
impl HostPlugin for WebGpu {
    fn id(&self) -> &'static str {
        WASI_WEBGPU_ID
    }

    fn world(&self) -> WitWorld {
        WitWorld {
            exports: HashSet::from([WitInterface::from("wasi:webgpu/webgpu")]),
            ..Default::default()
        }
    }

    async fn on_workload_item_bind<'a>(
        &self,
        component_handle: &mut WorkloadItem<'a>,
        interfaces: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        // Check if any of the interfaces are wasi:webgpu related
        if !interfaces.contains("wasi", "webgpu", &[]) {
            tracing::warn!(
                "WasiWebgpu plugin requested for non-wasi:webgpu interface(s): {:?}",
                interfaces
            );
            return Ok(());
        }

        tracing::debug!(
            workload_id = component_handle.id(),
            "Adding webgpu interfaces to linker for workload"
        );
        let linker = component_handle.linker()?;

        wasi_webgpu_wasmtime::add_to_linker(linker)?;

        let id = component_handle.id();
        tracing::debug!(
            workload_id = id,
            "Successfully added webgpu interfaces to linker for workload"
        );

        Ok(())
    }
}
