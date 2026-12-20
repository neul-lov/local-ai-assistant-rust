//! Port of tests/unit/test_model_memory.py: the memory estimator and governor (the 15 GB cap
//! arithmetic and its enforcement).
//!
//! Not ported here: reading the Qwen config through `discovery._mlx_architecture` (lai-infra-models
//! owns it; the architecture it yields is built directly below), the real Darwin memory probe and
//! `phys_footprint` (lai-platform, macOS only).

use std::sync::Arc;

use lai_application::memory::{estimate_model_memory, reservation_requests, ModelMemoryGovernor};
use lai_contracts::components::model_runtime::{
    InferenceParams, ModelArchitecture, ModelDescriptor, ModelEngine, ModelFamily, ModelFormat,
    ModelSource, MODEL_MEMORY_HARD_CAP_BYTES,
};
use lai_contracts::components::resources::{
    ResourceKind, ResourceReservationRequest, SystemMemory, SystemMemoryProbe,
};
use lai_contracts::config::ModelsConfig;
use lai_contracts::errors::{ErrorCode, ErrorKind};

const GB: i64 = 1_000_000_000;
const CAP: i64 = MODEL_MEMORY_HARD_CAP_BYTES;

/// What `_mlx_architecture` reads from the published Qwen3.5-9B config (hybrid layout: every 4th
/// layer has full attention).
fn qwen35_9b() -> ModelArchitecture {
    ModelArchitecture {
        architecture: "qwen3_5_text".into(),
        layers: 32,
        kv_layers: 8,
        kv_heads: 4,
        key_dim: 256,
        value_dim: 256,
        hidden_size: 4096,
        vocab_size: 248_320,
        native_context_length: 262_144,
    }
}

fn gemma4_12b() -> ModelArchitecture {
    ModelArchitecture {
        architecture: "gemma4".into(),
        layers: 48,
        kv_layers: 48,
        kv_heads: 8,
        key_dim: 256,
        value_dim: 256,
        hidden_size: 3840,
        vocab_size: 262_144,
        native_context_length: 131_072,
    }
}

fn descriptor(arch: ModelArchitecture, size: i64, format: ModelFormat) -> ModelDescriptor {
    ModelDescriptor {
        id: "gguf-0123456789abcdef".into(),
        display_name: "t".into(),
        family: ModelFamily::Other,
        engine: if format == ModelFormat::Gguf {
            ModelEngine::LlamaCpp
        } else {
            ModelEngine::Mlx
        },
        format,
        source: ModelSource::Managed,
        available: true,
        path: Some("/x".into()),
        size_bytes: size,
        quantization: None,
        architecture: Some(arch),
        note: None,
    }
}

fn params(ctx: i64) -> InferenceParams {
    InferenceParams {
        temperature: 0.7,
        top_p: 0.95,
        top_k: 40,
        context_length: ctx,
        max_tokens: 1024,
    }
}

struct FakeProbe;

impl SystemMemoryProbe for FakeProbe {
    fn system_memory(&self) -> SystemMemory {
        SystemMemory {
            total_bytes: 16 * GB,
            available_bytes: 9 * GB,
        }
    }
}

fn governor(budget: i64) -> ModelMemoryGovernor {
    ModelMemoryGovernor::new(Arc::new(move || budget), Arc::new(FakeProbe))
}

fn req(n: i64) -> ResourceReservationRequest {
    ResourceReservationRequest {
        owner: "model:x".into(),
        kind: ResourceKind::ModelWeights,
        memory_bytes: n,
    }
}

#[test]
fn qwen35_hybrid_layout_counts_only_full_attention_layers_for_kv() {
    let est = estimate_model_memory(
        &descriptor(qwen35_9b(), 5_950_000_000, ModelFormat::Mlx),
        &params(8192),
        &ModelsConfig::default(),
        CAP,
    )
    .unwrap();
    assert_eq!(
        est.kv_cache_bytes,
        8 * 4 * 512 * 8192 * 2 + 24 * 4096 * 256 * 4
    );
    assert!(7 * GB < est.total_bytes && est.total_bytes < 9 * GB && est.fits);
}

#[test]
fn gemma4_12b_q5_k_m_fits_at_8k_but_not_at_32k() {
    let model = descriptor(gemma4_12b(), 8_410_000_000, ModelFormat::Gguf);
    let config = ModelsConfig::default();
    let at_8k = estimate_model_memory(&model, &params(8192), &config, CAP).unwrap();
    assert!(at_8k.fits && at_8k.total_bytes < CAP);
    let at_32k = estimate_model_memory(&model, &params(32768), &config, CAP).unwrap();
    assert!(!at_32k.fits && at_32k.total_bytes > CAP);
}

#[test]
fn estimate_parts_add_up_and_scale_with_context() {
    let model = descriptor(gemma4_12b(), 8 * GB, ModelFormat::Gguf);
    let config = ModelsConfig::default();
    let small = estimate_model_memory(&model, &params(4096), &config, CAP).unwrap();
    let big = estimate_model_memory(&model, &params(8192), &config, CAP).unwrap();
    for e in [&small, &big] {
        assert_eq!(
            e.total_bytes,
            e.weights_bytes + e.kv_cache_bytes + e.overhead_bytes + e.inference_bytes
        );
    }
    assert_eq!(big.kv_cache_bytes, 2 * small.kv_cache_bytes);
    assert_eq!(
        big.overhead_bytes,
        config.engine_overhead_bytes + (8.0 * GB as f64 * 0.04) as i64
    );
}

#[test]
fn unknown_architecture_cannot_be_estimated() {
    let mut model = descriptor(gemma4_12b(), 8 * GB, ModelFormat::Gguf);
    model.architecture = None;
    let err =
        estimate_model_memory(&model, &params(8192), &ModelsConfig::default(), CAP).unwrap_err();
    assert!(err.is(ErrorKind::Protocol));
    assert_eq!(err.details["model_id"], "gguf-0123456789abcdef");
}

#[test]
fn reservation_requests_cover_every_component() {
    let est = estimate_model_memory(
        &descriptor(gemma4_12b(), 8 * GB, ModelFormat::Gguf),
        &params(8192),
        &ModelsConfig::default(),
        CAP,
    )
    .unwrap();
    let reqs = reservation_requests("model:x", &est);
    let mut kinds: Vec<ResourceKind> = reqs.iter().map(|r| r.kind).collect();
    kinds.sort();
    kinds.dedup();
    assert_eq!(
        kinds,
        [
            ResourceKind::ModelWeights,
            ResourceKind::KvCache,
            ResourceKind::EngineOverhead,
            ResourceKind::Inference
        ]
    );
    assert_eq!(
        reqs.iter().map(|r| r.memory_bytes).sum::<i64>(),
        est.total_bytes
    );
}

#[tokio::test]
async fn governor_never_exceeds_the_hard_cap_even_if_configured_higher() {
    let gov = governor(40 * GB);
    assert_eq!(gov.budget_bytes(), CAP);
    let leases = gov.reserve(vec![req(CAP)]).await.unwrap();
    let err = gov.reserve(vec![req(1)]).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::MemoryCapExceeded);
    let ids: Vec<_> = leases.iter().map(|l| l.id).collect();
    gov.release(&ids).await;
    assert_eq!(gov.reserved_bytes(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn governor_reservation_is_all_or_nothing_and_race_free() {
    let gov = Arc::new(governor(10 * GB));
    let err = gov
        .reserve(vec![req(6 * GB), req(5 * GB)])
        .await
        .unwrap_err();
    assert!(err.is(ErrorKind::MemoryCapExceeded));
    assert_eq!(gov.reserved_bytes(), 0);
    let tasks: Vec<_> = (0..5)
        .map(|_| {
            let gov = gov.clone();
            tokio::spawn(async move { gov.reserve(vec![req(4 * GB)]).await })
        })
        .collect();
    let mut ok = 0;
    for task in tasks {
        if task.await.unwrap().is_ok() {
            ok += 1;
        }
    }
    assert_eq!(ok, 2);
    assert_eq!(gov.reserved_bytes(), 8 * GB);
}

#[tokio::test]
async fn snapshot_reports_system_memory_and_the_measured_footprint() {
    // Python used the real Darwin probe; the probe is injected here.
    let gov = governor(5 * GB).with_measured(Arc::new(|| Some(123)));
    let snap = gov.snapshot().await;
    assert_eq!(snap.hard_cap_bytes, CAP);
    assert_eq!(snap.budget_bytes, 5 * GB);
    assert_eq!(snap.measured_model_bytes, Some(123));
    assert!(snap.system_total_bytes > 8 * GB);
    assert!(
        0 < snap.system_available_bytes && snap.system_available_bytes <= snap.system_total_bytes
    );
}

#[test]
fn context_cannot_be_smaller_than_the_reply() {
    let p = InferenceParams {
        context_length: 1024,
        max_tokens: 1024,
        ..params(8192)
    };
    assert!(p.validate().is_err());
}

#[test]
fn overflowing_architecture_metadata_is_refused_instead_of_wrapping() {
    let mut arch = gemma4_12b();
    arch.kv_layers = i64::MAX;
    arch.kv_heads = i64::MAX;
    arch.key_dim = i64::MAX;
    arch.value_dim = i64::MAX;
    let model = descriptor(arch, 8 * GB, ModelFormat::Gguf);
    let err = estimate_model_memory(&model, &params(8192), &ModelsConfig::default(), CAP)
        .unwrap_err();
    assert!(err.is(ErrorKind::Protocol));
    assert_eq!(err.details["model_id"], "gguf-0123456789abcdef");

    let mut arch = gemma4_12b();
    arch.layers = i64::MAX;
    arch.hidden_size = i64::MAX;
    arch.vocab_size = i64::MAX;
    let model = descriptor(arch, 8 * GB, ModelFormat::Gguf);
    let err = estimate_model_memory(&model, &params(32768), &ModelsConfig::default(), CAP)
        .unwrap_err();
    assert!(err.is(ErrorKind::Protocol));

    let mut arch = gemma4_12b();
    arch.key_dim = -1;
    let model = descriptor(arch, 8 * GB, ModelFormat::Gguf);
    let err = estimate_model_memory(&model, &params(8192), &ModelsConfig::default(), CAP)
        .unwrap_err();
    assert!(err.is(ErrorKind::Protocol));
}
