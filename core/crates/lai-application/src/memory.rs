//! Model memory estimation and the strict model-memory governor.
//!
//! Estimate = weights + KV cache + engine overhead + per-generation working memory.
//!
//! * weights: on-disk size of the weight files (quantized weights are mapped as-is).
//! * KV cache: `kv_layers × kv_heads × (key_dim + value_dim) × context × 2 bytes` (f16/bf16 cache)
//!   plus a fixed-size recurrent state for linear-attention layers of hybrid models.
//! * overhead: fixed engine runtime + a fraction of the weights (graph buffers, fragmentation).
//! * inference: for each concurrent generation, f32 logits for a prompt batch, activations, and the
//!   attention score matrix for a batch against the full context.
//!
//! The estimate is deliberately pessimistic. It is checked before anything is loaded; the measured
//! footprint of the engine process is then enforced against the same cap while the model is
//! resident.

use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use indexmap::IndexMap;
use uuid::Uuid;

use lai_contracts::components::model_runtime::{
    InferenceParams, MemoryEstimate, ModelDescriptor, MODEL_MEMORY_HARD_CAP_BYTES,
};
use lai_contracts::components::resources::{
    ResourceGovernor, ResourceKind, ResourceLease, ResourceReservationRequest, ResourceSnapshot,
    SystemMemoryProbe,
};
use lai_contracts::config::ModelsConfig;
use lai_contracts::errors::{LaiError, LaiResult};

use crate::governor::SystemGovernor;

pub const KV_BYTES_PER_ELEMENT: i64 = 2;
pub const F32: i64 = 4;
const RECURRENT_STATE_DIM: i64 = 256;

fn checked_prod(factors: &[i64]) -> Option<i64> {
    factors.iter().try_fold(1_i64, |acc, &f| acc.checked_mul(f))
}

fn checked_sum(items: &[i64]) -> Option<i64> {
    items.iter().try_fold(0_i64, |acc, &v| acc.checked_add(v))
}

pub fn estimate_model_memory(
    model: &ModelDescriptor,
    params: &InferenceParams,
    config: &ModelsConfig,
    budget_bytes: i64,
) -> LaiResult<MemoryEstimate> {
    let Some(arch) = &model.architecture else {
        return Err(
            LaiError::protocol("model architecture is unknown; cannot estimate memory")
                .detail("model_id", model.id.clone()),
        );
    };
    let ctx = params.context_length;
    let weights = model.size_bytes;
    let batch = config.batch_tokens.min(ctx);
    let parallel = config.parallel_generations;
    let inputs = [
        arch.layers,
        arch.kv_layers,
        arch.kv_heads,
        arch.key_dim,
        arch.value_dim,
        arch.hidden_size,
        arch.vocab_size,
        arch.native_context_length,
        ctx,
        weights,
        config.engine_overhead_bytes,
        batch,
        parallel,
    ];
    if inputs.iter().any(|v| *v < 0) {
        return Err(
            LaiError::protocol("model architecture metadata is out of range")
                .detail("model_id", model.id.clone()),
        );
    }
    let overflow = || {
        LaiError::protocol("model architecture metadata overflows the memory estimate")
            .detail("model_id", model.id.clone())
    };
    // All products and sums are checked: corrupt GGUF metadata (e.g. a huge block_count) must
    // fail the estimate instead of wrapping around (debug: panic, release: negative estimate that
    // passes the fit check).
    let dims = arch.key_dim.checked_add(arch.value_dim).ok_or_else(overflow)?;
    let kv_attention = checked_prod(&[
        arch.kv_layers,
        arch.kv_heads,
        dims,
        ctx,
        KV_BYTES_PER_ELEMENT,
    ])
    .ok_or_else(overflow)?;
    let recurrent_layers = (arch.layers - arch.kv_layers).max(0);
    let kv_recurrent = checked_prod(&[
        recurrent_layers,
        arch.hidden_size,
        RECURRENT_STATE_DIM,
        F32,
    ])
    .ok_or_else(overflow)?;
    let kv = kv_attention.checked_add(kv_recurrent).ok_or_else(overflow)?;
    let overhead_weight = (weights as f64 * config.overhead_fraction) as i64;
    let overhead = config
        .engine_overhead_bytes
        .checked_add(overhead_weight)
        .ok_or_else(overflow)?;
    let q_heads = arch.kv_heads.max(arch.hidden_size / arch.key_dim.max(1));
    let logits = arch.vocab_size.checked_mul(F32).ok_or_else(overflow)?;
    let activations = checked_prod(&[arch.hidden_size, F32, 4]).ok_or_else(overflow)?;
    let scores = checked_prod(&[ctx, q_heads, F32]).ok_or_else(overflow)?;
    let per_generation_base = checked_sum(&[logits, activations, scores]).ok_or_else(overflow)?;
    let per_generation = batch
        .checked_mul(per_generation_base)
        .ok_or_else(overflow)?;
    let inference = per_generation.checked_mul(parallel).ok_or_else(overflow)?;
    let total = checked_sum(&[weights, kv, overhead, inference]).ok_or_else(overflow)?;
    Ok(MemoryEstimate {
        weights_bytes: weights,
        kv_cache_bytes: kv,
        overhead_bytes: overhead,
        inference_bytes: inference,
        parallel_generations: parallel,
        total_bytes: total,
        budget_bytes,
        fits: total <= budget_bytes,
    })
}

pub fn reservation_requests(
    owner: &str,
    estimate: &MemoryEstimate,
) -> Vec<ResourceReservationRequest> {
    [
        (ResourceKind::ModelWeights, estimate.weights_bytes),
        (ResourceKind::KvCache, estimate.kv_cache_bytes),
        (ResourceKind::EngineOverhead, estimate.overhead_bytes),
        (ResourceKind::Inference, estimate.inference_bytes),
    ]
    .into_iter()
    .filter(|(_, size)| *size > 0)
    .map(|(kind, size)| ResourceReservationRequest {
        owner: owner.to_string(),
        kind,
        memory_bytes: size,
    })
    .collect()
}

pub type BudgetSource = Arc<dyn Fn() -> i64 + Send + Sync>;
pub type MeasuredSource = Arc<dyn Fn() -> Option<i64> + Send + Sync>;

/// `ResourceGovernor` for model memory. The budget never exceeds the 15 GB hard cap.
pub struct ModelMemoryGovernor {
    budget: BudgetSource,
    probe: Arc<dyn SystemMemoryProbe>,
    measured: RwLock<MeasuredSource>,
    /// Reservation is all-or-nothing under this lock (Python's `asyncio.Lock`; nothing is awaited
    /// while it is held, so a plain mutex keeps it race free).
    leases: Mutex<IndexMap<Uuid, ResourceLease>>,
    /// Phase 8: the system Resource Governor reported in the snapshot. It never changes the
    /// budget: `budget_bytes` stays `min(setting, 15 GB)` at every pressure level.
    system: RwLock<Option<SystemGovernor>>,
}

impl ModelMemoryGovernor {
    pub fn new(budget: BudgetSource, probe: Arc<dyn SystemMemoryProbe>) -> Self {
        Self {
            budget,
            probe,
            measured: RwLock::new(Arc::new(|| None)),
            leases: Mutex::new(IndexMap::new()),
            system: RwLock::new(None),
        }
    }

    pub fn set_system_governor(&self, governor: SystemGovernor) {
        *self.system.write().expect("governor lock") = Some(governor);
    }

    pub fn with_measured(self, measured: MeasuredSource) -> Self {
        self.set_measured_source(measured);
        self
    }

    pub fn budget_bytes(&self) -> i64 {
        (self.budget)().min(MODEL_MEMORY_HARD_CAP_BYTES)
    }

    pub fn set_measured_source(&self, measured: MeasuredSource) {
        *self.measured.write().expect("governor lock") = measured;
    }

    pub fn reserved_bytes(&self) -> i64 {
        self.leases
            .lock()
            .expect("governor lock")
            .values()
            .map(|l| l.memory_bytes)
            .sum()
    }

    pub async fn reserve(
        &self,
        requests: Vec<ResourceReservationRequest>,
    ) -> LaiResult<Vec<ResourceLease>> {
        let mut leases = self.leases.lock().expect("governor lock");
        let budget = self.budget_bytes();
        let reserved: i64 = leases.values().map(|l| l.memory_bytes).sum();
        let wanted: i64 = requests.iter().map(|r| r.memory_bytes).sum();
        if reserved + wanted > budget {
            return Err(
                LaiError::memory_cap_exceeded("the model memory cap would be exceeded")
                    .detail("requested_bytes", wanted)
                    .detail("reserved_bytes", reserved)
                    .detail("budget_bytes", budget)
                    .detail("hard_cap_bytes", MODEL_MEMORY_HARD_CAP_BYTES),
            );
        }
        let made: Vec<ResourceLease> = requests
            .into_iter()
            .map(|r| ResourceLease {
                id: Uuid::new_v4(),
                owner: r.owner,
                kind: r.kind,
                memory_bytes: r.memory_bytes,
            })
            .collect();
        for lease in &made {
            leases.insert(lease.id, lease.clone());
        }
        Ok(made)
    }

    pub async fn release(&self, lease_ids: &[Uuid]) {
        self.release_now(lease_ids);
    }

    /// `release` without awaiting (nothing in it waits); used by drop guards.
    pub fn release_now(&self, lease_ids: &[Uuid]) {
        let mut leases = self.leases.lock().expect("governor lock");
        for id in lease_ids {
            leases.shift_remove(id);
        }
    }

    pub async fn snapshot(&self) -> ResourceSnapshot {
        let measured = self.measured.read().expect("governor lock").clone();
        let system = self.system.read().expect("governor lock").clone();
        let governor = match system {
            Some(g) => g.state().await,
            // No system governor wired (unit tests of this type): off, NOMINAL.
            None => {
                SystemGovernor::new(None, Arc::new(|| false), Duration::from_secs(5), None)
                    .state()
                    .await
            }
        };
        let system_memory = self.probe.system_memory();
        ResourceSnapshot {
            budget_bytes: self.budget_bytes(),
            hard_cap_bytes: MODEL_MEMORY_HARD_CAP_BYTES,
            reserved_bytes: self.reserved_bytes(),
            measured_model_bytes: measured(),
            system_total_bytes: system_memory.total_bytes,
            system_available_bytes: system_memory.available_bytes,
            leases: self
                .leases
                .lock()
                .expect("governor lock")
                .values()
                .cloned()
                .collect(),
            governor,
        }
    }
}

#[async_trait]
impl ResourceGovernor for ModelMemoryGovernor {
    async fn reserve(
        &self,
        requests: Vec<ResourceReservationRequest>,
    ) -> LaiResult<Vec<ResourceLease>> {
        ModelMemoryGovernor::reserve(self, requests).await
    }

    async fn release(&self, lease_ids: Vec<Uuid>) -> LaiResult<()> {
        ModelMemoryGovernor::release(self, &lease_ids).await;
        Ok(())
    }

    async fn snapshot(&self) -> LaiResult<ResourceSnapshot> {
        Ok(ModelMemoryGovernor::snapshot(self).await)
    }
}
