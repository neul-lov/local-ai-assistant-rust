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
    let dims = arch
        .key_dim
        .checked_add(arch.value_dim)
        .ok_or_else(overflow)?;
    let kv_attention = checked_prod(&[
        arch.kv_layers,
        arch.kv_heads,
        dims,
        ctx,
        KV_BYTES_PER_ELEMENT,
    ])
    .ok_or_else(overflow)?;
    let recurrent_layers = (arch.layers - arch.kv_layers).max(0);
    let kv_recurrent =
        checked_prod(&[recurrent_layers, arch.hidden_size, RECURRENT_STATE_DIM, F32])
            .ok_or_else(overflow)?;
    let kv = kv_attention
        .checked_add(kv_recurrent)
        .ok_or_else(overflow)?;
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
/// Called (synchronously, under the governor's lock) to evict an evictable holder: it must stop
/// the process holding the memory and must not call back into the governor. The governor drops
/// the holder's leases itself.
pub type EvictFn = Arc<dyn Fn(&str) + Send + Sync>;

/// Leases that may be taken back for a non-evictable reservation (Phase 8.5: the embedding worker).
struct Evictable {
    lease_ids: Vec<Uuid>,
    evict: EvictFn,
}

/// `ResourceGovernor` for model memory. The budget never exceeds the 15 GB hard cap.
pub struct ModelMemoryGovernor {
    budget: BudgetSource,
    probe: Arc<dyn SystemMemoryProbe>,
    measured: RwLock<MeasuredSource>,
    /// Reservation is all-or-nothing under this lock (Python's `asyncio.Lock`; nothing is awaited
    /// while it is held, so a plain mutex keeps it race free).
    leases: Mutex<IndexMap<Uuid, ResourceLease>>,
    /// Phase 8.5: evictable holders in reservation order (guarded by `leases`' lock order: always
    /// taken after it).
    evictable: Mutex<Vec<Evictable>>,
    /// Phase 8.5: measured footprints of other budgeted processes (the embedding worker).
    extra_measured: RwLock<Vec<MeasuredSource>>,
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
            evictable: Mutex::new(Vec::new()),
            extra_measured: RwLock::new(Vec::new()),
            system: RwLock::new(None),
        }
    }

    pub fn set_system_governor(&self, governor: SystemGovernor) {
        *self.system.write().unwrap_or_else(|e| e.into_inner()) = Some(governor);
    }

    pub fn with_measured(self, measured: MeasuredSource) -> Self {
        self.set_measured_source(measured);
        self
    }

    pub fn budget_bytes(&self) -> i64 {
        (self.budget)().min(MODEL_MEMORY_HARD_CAP_BYTES)
    }

    pub fn set_measured_source(&self, measured: MeasuredSource) {
        *self.measured.write().unwrap_or_else(|e| e.into_inner()) = measured;
    }

    pub fn reserved_bytes(&self) -> i64 {
        self.leases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|l| l.memory_bytes)
            .sum()
    }

    /// All-or-nothing reservation for the chat/generation model (or any non-evictable holder).
    /// When the budget is short and evicting evictable holders (oldest first) would make room,
    /// they are evicted; otherwise nothing is evicted and `MEMORY_CAP_EXCEEDED` is returned.
    pub async fn reserve(
        &self,
        requests: Vec<ResourceReservationRequest>,
    ) -> LaiResult<Vec<ResourceLease>> {
        self.reserve_inner(requests, None)
    }

    /// Reserve leases that yield to every non-evictable reservation: `evict` is called when the
    /// room is needed. An evictable reservation never evicts anything itself.
    pub async fn reserve_evictable(
        &self,
        requests: Vec<ResourceReservationRequest>,
        evict: EvictFn,
    ) -> LaiResult<Vec<ResourceLease>> {
        self.reserve_inner(requests, Some(evict))
    }

    fn reserve_inner(
        &self,
        requests: Vec<ResourceReservationRequest>,
        evict: Option<EvictFn>,
    ) -> LaiResult<Vec<ResourceLease>> {
        let mut leases = self.leases.lock().unwrap_or_else(|e| e.into_inner());
        let mut evictable = self.evictable.lock().unwrap_or_else(|e| e.into_inner());
        let budget = self.budget_bytes();
        let reserved: i64 = leases.values().map(|l| l.memory_bytes).sum();
        let wanted: i64 = requests.iter().map(|r| r.memory_bytes).sum();
        if reserved + wanted > budget {
            let bytes_of = |leases: &IndexMap<Uuid, ResourceLease>, holder: &Evictable| -> i64 {
                holder
                    .lease_ids
                    .iter()
                    .filter_map(|id| leases.get(id))
                    .map(|l| l.memory_bytes)
                    .sum()
            };
            let reclaimable: i64 = evictable.iter().map(|h| bytes_of(&leases, h)).sum();
            if evict.is_some() || reserved - reclaimable + wanted > budget {
                return Err(LaiError::memory_cap_exceeded(
                    "the model memory cap would be exceeded",
                )
                .detail("requested_bytes", wanted)
                .detail("reserved_bytes", reserved)
                .detail("budget_bytes", budget)
                .detail("hard_cap_bytes", MODEL_MEMORY_HARD_CAP_BYTES));
            }
            let mut free = budget - reserved;
            while free < wanted && !evictable.is_empty() {
                let holder = evictable.remove(0);
                let owner = holder
                    .lease_ids
                    .first()
                    .and_then(|id| leases.get(id))
                    .map(|l| l.owner.clone())
                    .unwrap_or_default();
                free += bytes_of(&leases, &holder);
                for id in &holder.lease_ids {
                    leases.shift_remove(id);
                }
                log::warn!(
                    "resources.evicted owner={owner} for={}",
                    requests.first().map_or("", |r| r.owner.as_str())
                );
                (holder.evict)(&owner);
            }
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
        if let Some(evict) = evict {
            evictable.push(Evictable {
                lease_ids: made.iter().map(|l| l.id).collect(),
                evict,
            });
        }
        Ok(made)
    }

    /// Bytes held by evictable leases.
    pub fn evictable_bytes(&self) -> i64 {
        let leases = self.leases.lock().unwrap_or_else(|e| e.into_inner());
        let evictable = self.evictable.lock().unwrap_or_else(|e| e.into_inner());
        evictable
            .iter()
            .flat_map(|h| h.lease_ids.iter())
            .filter_map(|id| leases.get(id))
            .map(|l| l.memory_bytes)
            .sum()
    }

    /// Count another budgeted process's measured footprint (Phase 8.5: the embedding worker).
    pub fn add_measured_source(&self, measured: MeasuredSource) {
        self.extra_measured
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .push(measured);
    }

    /// Measured footprint of every budgeted process (`None` when nothing is measured).
    pub fn measured_total(&self) -> Option<i64> {
        let main = self
            .measured
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let extra = self
            .extra_measured
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let values: Vec<i64> = std::iter::once(main())
            .chain(extra.iter().map(|m| m()))
            .flatten()
            .collect();
        if values.is_empty() {
            None
        } else {
            Some(values.iter().sum())
        }
    }

    pub async fn release(&self, lease_ids: &[Uuid]) {
        self.release_now(lease_ids);
    }

    /// `release` without awaiting (nothing in it waits); used by drop guards.
    pub fn release_now(&self, lease_ids: &[Uuid]) {
        let mut leases = self.leases.lock().unwrap_or_else(|e| e.into_inner());
        for id in lease_ids {
            leases.shift_remove(id);
        }
        let mut evictable = self.evictable.lock().unwrap_or_else(|e| e.into_inner());
        evictable.retain(|h| h.lease_ids.iter().any(|id| leases.contains_key(id)));
    }

    pub async fn snapshot(&self) -> ResourceSnapshot {
        let system = self
            .system
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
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
            measured_model_bytes: self.measured_total(),
            system_total_bytes: system_memory.total_bytes,
            system_available_bytes: system_memory.available_bytes,
            leases: self
                .leases
                .lock()
                .unwrap_or_else(|e| e.into_inner())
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
