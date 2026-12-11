mod actor;
mod bytecode;
mod compute;
mod ingress;
mod journal;
mod runtime;
mod storage;

use anyhow::{ensure, Context, Result};
use clap::{Args, Parser};
use runtime::{Config, Input, Snapshot};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use std::{
    io::{self, Write},
    path::PathBuf,
};

#[derive(Args, Clone, Debug, Serialize, Deserialize)]
struct Limits {
    #[arg(long, default_value_t = 2)]
    workers: usize,
    #[arg(long, default_value_t = 2)]
    compute_workers: usize,
    #[arg(long, default_value_t = 128)]
    mailbox: usize,
    #[arg(long, default_value_t = 8 * 1024 * 1024)]
    mailbox_bytes: usize,
    #[arg(long, default_value_t = 256)]
    max_pending: usize,
    #[arg(long, default_value_t = 64 * 1024 * 1024)]
    max_bytes: usize,
    #[arg(long, default_value_t = 100000)]
    max_actors: usize,
    #[arg(long, default_value_t = 128)]
    quantum: usize,
    #[arg(long, default_value_t = 30000)]
    timeout_ms: u64,
    #[arg(long, default_value_t = 1)]
    seed: u64,
    #[arg(long, default_value_t = 100000)]
    max_events: usize,
}

#[derive(Parser, Debug)]
#[command(version, about = "Run Synotra IR or serve the CPU task registry")]
struct Cli {
    /// Compiled .syi program
    #[arg(required_unless_present = "listen", conflicts_with = "listen")]
    program: Option<PathBuf>,
    /// Serve registered numeric functions on this TCP address
    #[arg(long)]
    listen: Option<String>,
    #[arg(long, requires = "listen", default_value = "worker")]
    worker_id: String,
    #[arg(long, default_value_t = 1)]
    model_version: i64,
    /// Ordered worker addresses for configured or remote task placement
    #[arg(long, value_delimiter = ',')]
    remote: Vec<String>,
    /// JSON array of timestamped external messages
    #[arg(long)]
    inputs: Option<PathBuf>,
    /// Advance simulation timers to this inclusive time after the last input
    #[arg(long, conflicts_with_all = ["paced_inputs", "replay"])]
    through: Option<u64>,
    /// Save the drained execution after all inputs
    #[arg(long)]
    checkpoint: Option<PathBuf>,
    /// Resume saved actors, without invoking main.run again
    #[arg(long)]
    restore: Option<PathBuf>,
    /// Admit timestamped inputs on a real-time schedule, including during outstanding work
    #[arg(long, conflicts_with_all = ["record", "replay", "deterministic"])]
    paced_inputs: bool,
    /// Ordered execution with a simulation clock
    #[arg(long)]
    deterministic: bool,
    /// Save a replay journal for an ordered run, including native task outcomes
    #[arg(long, conflicts_with = "replay")]
    record: Option<PathBuf>,
    /// Reinject a journal with a comparison-only output sink
    #[arg(long, conflicts_with_all = ["inputs", "remote", "restore", "checkpoint", "record"])]
    replay: Option<PathBuf>,
    /// Save diagnostic events as JSON
    #[arg(long)]
    trace: Option<PathBuf>,
    /// Actor fields to sample in diagnostic events
    #[arg(long, value_delimiter = ',')]
    state_fields: Vec<String>,
    #[arg(long, default_value_t = 1)]
    state_every: usize,
    /// Write machine-readable execution measurements
    #[arg(long)]
    metrics: Option<PathBuf>,
    #[command(flatten)]
    limits: Limits,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    transfer_bytes: u64,
    through: Option<u64>,
    state_fields: Vec<String>,
    state_every: usize,
    limits: Limits,
    endpoints: Vec<String>,
    tasks: journal::Entries,
    generation: u64,
    initial: Option<Snapshot>,
    inputs: Vec<Input>,
    outputs: Vec<String>,
    decisions: Vec<Json>,
    final_state: String,
    completed: bool,
}

fn fresh_generation() -> Result<u64> {
    let mut bytes = [0; 8];
    getrandom::getrandom(&mut bytes).map_err(|e| anyhow::anyhow!("generation entropy: {e}"))?;
    Ok((u64::from_le_bytes(bytes) & i64::MAX as u64).max(1))
}

fn decisions(events: &[runtime::Event]) -> Result<Vec<Json>> {
    events
        .iter()
        .map(|e| {
            let mut value = serde_json::to_value(e)?;
            if let Some(map) = value.as_object_mut() {
                // Host measurements and sampled state belong to the diagnostic trace.
                for key in ["pid", "worker_id", "elapsed_ns", "wait_ns", "state"] {
                    map.remove(key);
                }
            }
            Ok(value)
        })
        .collect()
}

fn signature(snapshot: &Snapshot) -> Result<String> {
    // serde_json::Value sorts object keys independently of Rust HashMap seeds.
    Ok(storage::digest(&serde_json::to_vec(
        &serde_json::to_value(snapshot)?,
    )?))
}

fn main() -> Result<()> {
    let args = Cli::parse();
    if let Some(address) = &args.listen {
        compute::serve(
            address,
            &args.worker_id,
            compute::CODE_VERSION,
            args.model_version,
        )?;
        return Ok(());
    }
    let bytes = storage::read(args.program.as_ref().context("missing program")?)?;
    let code = storage::digest(&bytes);
    let program = serde_json::from_slice(&bytes).context("invalid Synotra IR")?;
    let model = args.model_version;
    let deterministic = args.deterministic || args.replay.is_some() || args.record.is_some();
    let mut replay: Option<Journal> = args
        .replay
        .as_deref()
        .map(|p| storage::load(p, "journal", &code, model))
        .transpose()?;
    let (limits, generation, initial, inputs) = if let Some(j) = &replay {
        ensure!(j.completed, "incomplete replay journal");
        (
            j.limits.clone(),
            j.generation,
            j.initial.clone(),
            j.inputs.clone(),
        )
    } else {
        let initial = args
            .restore
            .as_deref()
            .map(|p| storage::load(p, "checkpoint", &code, model))
            .transpose()?;
        let inputs = match &args.inputs {
            Some(path) => {
                serde_json::from_slice(&storage::read(path)?).context("invalid inputs")?
            }
            None => vec![],
        };
        (args.limits.clone(), fresh_generation()?, initial, inputs)
    };
    ensure!(
        (1..=128).contains(&limits.workers) && (1..=128).contains(&limits.compute_workers),
        "workers must be between 1 and 128"
    );
    ensure!(
        limits.quantum > 0 && limits.timeout_ms > 0 && limits.timeout_ms <= 86_400_000,
        "invalid quantum or timeout"
    );
    ensure!(
        args.state_every > 0 && limits.max_actors > 0 && limits.max_actors <= 1_000_000,
        "invalid sampling or actor limit"
    );
    let endpoints = replay
        .as_ref()
        .map(|j| j.endpoints.clone())
        .unwrap_or(args.remote);
    let task_journal = if args.record.is_some() || replay.is_some() {
        journal::TaskJournal::new(
            replay.as_mut().map(|j| std::mem::take(&mut j.tasks)),
            limits.max_bytes,
        )
    } else {
        journal::TaskJournal::default()
    };
    let through = replay.as_ref().map(|j| j.through).unwrap_or(args.through);
    let state_fields = replay
        .as_ref()
        .map(|j| j.state_fields.clone())
        .unwrap_or(args.state_fields);
    let state_every = replay.as_ref().map_or(args.state_every, |j| j.state_every);
    let config = Config {
        through,
        paced_inputs: args.paced_inputs,
        task_journal: task_journal.clone(),
        max_actors: limits.max_actors,
        workers: limits.workers,
        compute_workers: limits.compute_workers,
        quantum: limits.quantum,
        mailbox: limits.mailbox,
        mailbox_bytes: limits.mailbox_bytes,
        max_bytes: limits.max_bytes,
        max_pending: limits.max_pending,
        timeout_ms: limits.timeout_ms,
        generation,
        seed: limits.seed,
        remotes: endpoints.clone(),
        deterministic,
        model_version: model,
        trace: args.trace.is_some() || args.record.is_some() || replay.is_some(),
        max_events: limits.max_events,
        state_fields: state_fields.clone(),
        state_every,
        ..Default::default()
    };
    let start = std::time::Instant::now();
    let record = args.record.is_some();
    let saved = if record {
        Some((initial.clone(), inputs.clone()))
    } else {
        None
    };
    let result = runtime::run(program, config, initial, inputs)?;
    let tasks = task_journal.finish()?;
    let recorded_bytes = replay.as_ref().map(|j| j.transfer_bytes);
    if let Some(j) = replay {
        ensure!(j.outputs == result.outputs, "replay output mismatch");
        ensure!(
            j.final_state == signature(&result.snapshot)?,
            "replay state mismatch"
        );
        ensure!(
            j.decisions == decisions(&result.events)?,
            "replay event order or result mismatch"
        );
        eprintln!("Replay matched {} output chunks", result.outputs.len());
    } else {
        if let Some(path) = &args.checkpoint {
            storage::save(path, "checkpoint", &code, model, &result.snapshot)?;
        }
        if let (Some(path), Some((initial, inputs))) = (&args.record, saved) {
            let journal = Journal {
                transfer_bytes: result.bytes_transferred,
                through,
                state_fields,
                state_every,
                endpoints,
                tasks,
                limits,
                generation,
                initial,
                inputs,
                outputs: result.outputs.clone(),
                decisions: decisions(&result.events)?,
                final_state: signature(&result.snapshot)?,
                completed: true,
            };
            storage::save(path, "journal", &code, model, &journal)?;
        }
        let mut sink = io::stdout().lock();
        for output in &result.outputs {
            sink.write_all(output.as_bytes())?;
        }
        sink.flush()?;
    }
    if let Some(path) = &args.trace {
        let trace = serde_json::json!({"run_id":fresh_generation()?,"generation":generation,"code":code,"model_version":model,"events":result.events});
        std::fs::write(path, serde_json::to_vec(&trace)?)?;
    }
    if let Some(path) = args.metrics {
        std::fs::write(
            path,
            serde_json::to_vec(&serde_json::json!({
                "elapsed_us":start.elapsed().as_micros(), "transfer_bytes":result.bytes_transferred,
                "recorded_transfer_bytes":recorded_bytes,
                "actor_workers":if deterministic {1} else {args.limits.workers},
                "actors":result.snapshot.actors.len(), "dispatches":result.dispatches,
                "total_ready_wait_ns":result.ready_wait_ns, "max_ready_wait_us":result.max_ready_wait_us
            }))?,
        )?;
    }
    Ok(())
}
