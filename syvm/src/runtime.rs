use crate::actor::{self, Action, Code, Fields, Turn};
use crate::bytecode::{IrProgram, Value};
use crate::compute::{self, Buffer, TaskRequest};
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug)]
pub struct Config {
    pub paced_inputs: bool,
    pub through: Option<u64>,
    pub task_journal: crate::journal::TaskJournal,
    pub workers: usize,
    pub compute_workers: usize,
    pub mailbox: usize,
    pub mailbox_bytes: usize,
    pub max_pending: usize,
    pub max_bytes: usize,
    pub quantum: usize,
    pub generation: u64,
    pub seed: u64,
    pub deterministic: bool,
    pub timeout_ms: u64,
    pub remotes: Vec<String>,
    pub trace: bool,
    pub max_events: usize,
    pub model_version: i64,
    pub state_fields: Vec<String>,
    pub state_every: usize,
    pub max_actors: usize,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            paced_inputs: false,
            through: None,
            task_journal: Default::default(),
            workers: 2,
            compute_workers: 2,
            mailbox: 1024,
            mailbox_bytes: 8 << 20,
            max_pending: 1024,
            max_bytes: 64 << 20,
            quantum: 128,
            generation: 1,
            seed: 1,
            deterministic: false,
            timeout_ms: 30000,
            remotes: vec![],
            trace: false,
            max_events: 100000,
            model_version: 1,
            state_fields: vec![],
            state_every: 1,
            max_actors: 100000,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub at: u64,
    pub target: String,
    pub message: Value,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedActor {
    pub kind: String,
    pub fields: Fields,
    pub rng: u64,
    pub stopped: Option<String>,
    pub watchers: BTreeSet<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Timer {
    pub parent_event: u64,
    pub real: bool,
    pub due: u64,
    pub sequence: u64,
    pub target: String,
    pub message: Value,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub actors: BTreeMap<String, SavedActor>,
    pub timers: Vec<Timer>,
    pub sim_time: u64,
    pub next_id: u64,
    pub next_event: u64,
    pub seed: u64,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Event {
    pub event_id: u64,
    pub parent_event_id: Option<u64>,
    pub actor_id: String,
    pub generation: u64,
    pub task_id: Option<u64>,
    pub input_version: Option<i64>,
    pub state_version: Option<i64>,
    pub model_version: Option<i64>,
    pub sim_time: u64,
    pub kind: String,
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<Fields>,
}
pub struct Report {
    pub snapshot: Snapshot,
    pub outputs: Vec<String>,
    pub events: Vec<Event>,
    pub bytes_transferred: u64,
    pub max_ready_wait_us: u64,
    pub ready_wait_ns: u64,
    pub dispatches: u64,
}
struct Envelope {
    method: String,
    args: Vec<Value>,
    reply: Option<u64>,
    event: u64,
    control: bool,
    bytes: usize,
}
#[derive(Default)]
struct Slot {
    frame_bytes: usize,
    mailbox: VecDeque<Envelope>,
    bytes: usize,
    normal: usize,
    turn: Option<Turn>,
    active: bool,
    worker: bool,
    waiting: Option<(u64, Option<usize>, bool)>,
    reply: Option<u64>,
    parent: u64,
    ready: Option<Instant>,
}
struct Ask {
    parent: u64,
    sync: bool,
    bytes: usize,
    owner: String,
    target: String,
    due: u64,
    result: Option<Result<Value, String>>,
}
#[derive(Clone)]
struct Task {
    owner: String,
    generation: u64,
    input: i64,
    state: i64,
    model: i64,
    parent: u64,
    due: u64,
    reserved: usize,
    terminal: bool,
}
struct Job {
    id: String,
    turn: Turn,
}
struct Work {
    req: TaskRequest,
    endpoints: Vec<String>,
    deadline: Instant,
}
enum Delivery {
    Slice {
        id: String,
        turn: Turn,
        action: Result<Action>,
    },
    Computed {
        transferred: u64,
        id: u64,
        generation: u64,
        outcome: Result<compute::Execution, String>,
    },
}
struct Pool<T> {
    send: mpsc::SyncSender<T>,
}
impl<T: Send + 'static> Pool<T> {
    fn new(
        workers: usize,
        capacity: usize,
        job: impl Fn(T) + Send + Sync + 'static,
    ) -> Result<Self> {
        let (send, recv) = mpsc::sync_channel(capacity);
        let recv = Arc::new(Mutex::new(recv));
        let job = Arc::new(job);
        for _ in 0..workers {
            let recv = Arc::clone(&recv);
            let job = Arc::clone(&job);
            std::thread::Builder::new().spawn(move || loop {
                let next = recv.lock().unwrap().recv();
                match next {
                    Ok(v) => job(v),
                    Err(_) => break,
                }
            })?;
        }
        Ok(Self { send })
    }
}
struct Runtime {
    cfg: Config,
    code: Arc<Code>,
    state: Snapshot,
    slots: HashMap<String, Slot>,
    ready: VecDeque<String>,
    busy: usize,
    asks: BTreeMap<u64, Ask>,
    tasks: BTreeMap<u64, Task>,
    results: BTreeMap<u64, (u64, Result<compute::Execution, String>)>,
    working: BTreeMap<u64, usize>,
    workers: Pool<Job>,
    compute: Pool<Work>,
    recv: mpsc::Receiver<Delivery>,
    start: Instant,
    cap_bytes: usize,
    controls: usize,
    output_bytes: usize,
    trace_bytes: usize,
    events: Vec<Event>,
    outputs: Vec<String>,
    bytes_transferred: u64,
    ready_wait_ns: u64,
    max_ready_wait_us: u64,
    dispatches: u64,
}
pub fn run(
    program: IrProgram,
    mut cfg: Config,
    restored: Option<Snapshot>,
    inputs: Vec<Input>,
) -> Result<Report> {
    ensure!(
        cfg.workers > 0
            && cfg.workers <= 256
            && cfg.compute_workers > 0
            && cfg.compute_workers <= 256
            && cfg.max_pending > 0
            && cfg.max_pending <= 1_000_000
            && cfg.max_bytes > 0
            && cfg.quantum > 0
            && cfg.quantum <= 1_000_000
            && cfg.generation > 0
            && cfg.generation <= i64::MAX as u64,
        "invalid scheduler configuration"
    );
    if cfg.deterministic {
        cfg.workers = 1
    }
    let code = Arc::new(Code::new(program)?);
    let start = Instant::now();
    let (tx, recv) = mpsc::channel();
    let instructions = code.clone();
    let ctl = tx.clone();
    let quantum = cfg.quantum;
    let max_bytes = cfg.max_bytes;
    let workers = Pool::new(cfg.workers, cfg.workers, move |mut job: Job| {
        let action = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            job.turn.step(&instructions, quantum, max_bytes)
        }))
        .unwrap_or_else(|_| Err(anyhow!("handler panic")));
        let _ = ctl.send(Delivery::Slice {
            id: job.id,
            turn: job.turn,
            action,
        });
    })?;
    let task_journal = cfg.task_journal.clone();
    let compute = Pool::new(cfg.compute_workers, cfg.max_pending, move |mut w: Work| {
        let left = w.deadline.saturating_duration_since(Instant::now());
        w.req.budget_ms = w
            .req
            .budget_ms
            .min(left.as_millis().min(u64::MAX as u128) as u64);
        let mut transferred = 0;
        let outcome = task_journal.invoke(&w.req, &w.endpoints, || {
            if left.is_zero() {
                Err("DeadlineExceeded".into())
            } else {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    compute::execute_counted(&w.req, &w.endpoints, &mut transferred)
                }))
                .map_err(|_| "NativePanic".to_string())
                .and_then(|v| v.map_err(|e| e.kind().to_string()))
            }
        });
        let _ = tx.send(Delivery::Computed {
            transferred,
            id: w.req.task_id,
            generation: w.req.generation,
            outcome,
        });
    })?;
    let fresh = restored.is_none();
    let state = restored.unwrap_or(Snapshot {
        actors: BTreeMap::new(),
        timers: vec![],
        sim_time: 0,
        next_id: 1,
        next_event: 1,
        seed: cfg.seed,
    });
    let mut r = Runtime {
        cfg,
        code,
        state,
        slots: HashMap::new(),
        ready: VecDeque::new(),
        busy: 0,
        asks: BTreeMap::new(),
        tasks: BTreeMap::new(),
        results: BTreeMap::new(),
        working: BTreeMap::new(),
        workers,
        compute,
        recv,
        start,
        cap_bytes: 0,
        controls: 0,
        output_bytes: 0,
        trace_bytes: 0,
        events: vec![],
        outputs: vec![],
        bytes_transferred: 0,
        ready_wait_ns: 0,
        max_ready_wait_us: 0,
        dispatches: 0,
    };
    if fresh {
        let args = match r.code.function("main", "$init").ok() {
            Some(f) if f.params.len() == 1 && f.params[0].1 == "String" => {
                vec![Value::ConstString("main".into())]
            }
            _ => vec![],
        };
        r.spawn("main".into(), "main".into(), args, 0)?;
        r.enqueue("main", "run".into(), vec![], None, 0, true)?;
    } else {
        r.restore()?;
    }
    let inputs = if r.cfg.paced_inputs {
        ensure!(
            !r.cfg.deterministic,
            "paced inputs require the real-time execution mode"
        );
        let mut source = crate::ingress::Paced::new(inputs, r.state.sim_time)?;
        r.drive(Some(&mut source))?;
        Vec::new()
    } else {
        inputs
    };
    r.drain()?;
    let mut inputs = inputs.into_iter().peekable();
    while let Some(first) = inputs.next() {
        let at = first.at;
        ensure!(
            at >= r.state.sim_time,
            "simulation input time went backwards"
        );
        r.advance_before(at)?;
        r.state.sim_time = at;
        r.fire_timers()?;
        r.input(first)?;
        while inputs.peek().is_some_and(|i| i.at == at) {
            r.input(inputs.next().unwrap())?;
        }
        r.drain()?;
    }
    if let Some(at) = r.cfg.through {
        ensure!(
            at >= r.state.sim_time,
            "simulation horizon precedes current time"
        );
        r.advance_before(at)?;
        r.state.sim_time = at;
        r.fire_timers()?;
        r.drain()?;
    }
    let now = r.now();
    for t in &mut r.state.timers {
        if t.real {
            t.due = t.due.saturating_sub(now);
        }
    }
    for a in r.state.actors.values() {
        for v in a.fields.values() {
            check_storable(v, &r.state.actors)?;
        }
    }
    ensure!(r.asks.is_empty(), "UnsafeCheckpoint: live future");
    Ok(Report {
        snapshot: r.state,
        outputs: r.outputs,
        events: r.events,
        bytes_transferred: r.bytes_transferred,
        max_ready_wait_us: r.max_ready_wait_us,
        ready_wait_ns: r.ready_wait_ns,
        dispatches: r.dispatches,
    })
}
impl Runtime {
    // Deliver earlier timers on their own tick. At the input tick the caller
    // admits due timers first, then all equal-time inputs, before dispatch.
    fn advance_before(&mut self, at: u64) -> Result<()> {
        while let Some(tick) = self
            .state
            .timers
            .iter()
            .filter(|t| (!t.real || self.cfg.deterministic) && t.due < at)
            .map(|t| t.due)
            .min()
        {
            self.state.sim_time = self.state.sim_time.max(tick);
            self.fire_timers()?;
            self.drain()?;
        }
        ensure!(
            self.state.sim_time <= at,
            "input precedes completed logical deadline"
        );
        Ok(())
    }
    fn now(&self) -> u64 {
        if self.cfg.deterministic {
            self.state.sim_time
        } else {
            self.start.elapsed().as_millis() as u64
        }
    }
    fn id(&mut self) -> Result<u64> {
        let id = self.state.next_id;
        ensure!(id < i64::MAX as u64, "id space exhausted");
        self.state.next_id += 1;
        Ok(id)
    }
    fn reserve(&mut self, bytes: usize) -> Result<()> {
        let n = self
            .cap_bytes
            .checked_add(bytes)
            .ok_or_else(|| anyhow!("Full: bytes"))?;
        ensure!(n <= self.cfg.max_bytes, "Full: retained bytes");
        self.cap_bytes = n;
        Ok(())
    }
    fn trace(
        &mut self,
        owner: &str,
        parent: u64,
        kind: &str,
        outcome: &str,
        task: Option<(u64, &Task)>,
    ) -> Result<u64> {
        let id = self.state.next_event;
        self.state.next_event = id.checked_add(1).context("event IDs exhausted")?;
        if self.cfg.trace {
            ensure!(
                self.events.len() < self.cfg.max_events,
                "Full: trace events"
            );
            let state = if kind == "return"
                && !self.cfg.state_fields.is_empty()
                && self.cfg.state_every > 0
                && id % self.cfg.state_every as u64 == 0
            {
                self.state.actors.get(owner).map(|a| {
                    a.fields
                        .iter()
                        .filter(|(k, _)| self.cfg.state_fields.contains(k))
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect::<Fields>()
                })
            } else {
                None
            };
            let bytes = state.as_ref().map_or(0, fields_size)
                + owner.len()
                + outcome.len()
                + kind.len()
                + 128;
            self.trace_bytes = self
                .trace_bytes
                .checked_add(bytes)
                .context("Full: diagnostic bytes")?;
            ensure!(
                self.trace_bytes <= self.cfg.max_bytes,
                "Full: diagnostic bytes"
            );
            let t = task.map(|(_, t)| t);
            self.events.push(Event {
                event_id: id,
                parent_event_id: (parent != 0).then_some(parent),
                actor_id: owner.into(),
                generation: self.cfg.generation,
                task_id: task.map(|(i, _)| i),
                input_version: t.map(|t| t.input),
                state_version: t.map(|t| t.state),
                model_version: t.map(|t| t.model),
                sim_time: self.state.sim_time,
                kind: kind.into(),
                outcome: outcome.into(),
                state,
            });
        }
        Ok(id)
    }
    fn input(&mut self, input: Input) -> Result<()> {
        let Value::Message { type_name, .. } = &input.message else {
            bail!("ProtocolMismatch: expected message")
        };
        ensure!(
            self.code.schemas.contains_key(type_name),
            "ProtocolMismatch: unknown or reserved input"
        );
        self.validate_value(&input.message, type_name, 0, false)?;
        let event = self.trace(&input.target, 0, "input", type_name, None)?;
        self.route(&input.target, input.message, None, event, false)
    }
    fn validate_value(&self, v: &Value, ty: &str, depth: usize, saved: bool) -> Result<()> {
        ensure!(depth < 64, "ProtocolMismatch: value too deep");
        let ok = match v {
            Value::ConstInt(n) => ty == "Int" || (ty == "Unit" && *n == 0),
            Value::ConstString(_) => ty == "String",
            Value::ConstBool(_) => ty == "Bool",
            Value::ConstFloat32(_) => ty == "Float32",
            Value::ConstFloat64(_) => ty == "Float64",
            Value::Buffer(_) => ty == "Buffer",
            Value::ActorRef(id) => self
                .state
                .actors
                .get(id)
                .is_some_and(|a| ty == format!("ActorRef<{}>", a.kind)),
            Value::List(l) => {
                if let Some(el) = ty
                    .strip_prefix("Array<")
                    .or_else(|| ty.strip_prefix("List<"))
                    .and_then(|s| s.strip_suffix('>'))
                {
                    for item in l {
                        self.validate_value(item, el, depth + 1, saved)?;
                    }
                    true
                } else {
                    false
                }
            }
            Value::Set(items) if ty.starts_with("Set<") => {
                let el = generic_args(ty, "Set", 1)?[0];
                for item in items {
                    self.validate_value(item, el, depth + 1, saved)?;
                }
                true
            }
            Value::Map(items) if ty.starts_with("Map<") => {
                let args = generic_args(ty, "Map", 2)?;
                for (k, v) in items {
                    self.validate_value(k, args[0], depth + 1, saved)?;
                    self.validate_value(v, args[1], depth + 1, saved)?;
                }
                true
            }
            Value::Entry(k, v) if ty.starts_with("Entry<") => {
                let args = generic_args(ty, "Entry", 2)?;
                self.validate_value(k, args[0], depth + 1, saved)?;
                self.validate_value(v, args[1], depth + 1, saved)?;
                true
            }
            Value::Message { type_name, fields }
                if ty.starts_with("Option<") || ty.starts_with("Result<") =>
            {
                let payload = match type_name.as_str() {
                    "$none" if ty.starts_with("Option<") => None,
                    "$some" => Some(generic_args(ty, "Option", 1)?[0]),
                    "$ok" => Some(generic_args(ty, "Result", 2)?[0]),
                    "$err" => Some(generic_args(ty, "Result", 2)?[1]),
                    _ => bail!("ProtocolMismatch: invalid tagged value"),
                };
                ensure!(
                    fields.len() == usize::from(payload.is_some()),
                    "ProtocolMismatch: tag fields"
                );
                if let Some(inner) = payload {
                    self.validate_value(
                        fields
                            .get("value")
                            .context("ProtocolMismatch: missing tag value")?,
                        inner,
                        depth + 1,
                        saved,
                    )?;
                }
                true
            }
            Value::Message { type_name, fields }
                if type_name == ty && matches!(ty, "TaskResult" | "ActorStopped") =>
            {
                ensure!(saved, "ProtocolMismatch: external system event");
                let schema: &[(&str, &str)] = if ty == "TaskResult" {
                    &[
                        ("id", "Int"),
                        ("generation", "Int"),
                        ("inputVersion", "Int"),
                        ("stateVersion", "Int"),
                        ("modelVersion", "Int"),
                        ("value", "Buffer"),
                        ("error", "String"),
                    ]
                } else {
                    &[("actor", "String"), ("reason", "String")]
                };
                ensure!(fields.len() == schema.len(), "invalid system event fields");
                for (name, field_ty) in schema {
                    self.validate_value(
                        fields.get(*name).context("missing system event field")?,
                        field_ty,
                        depth + 1,
                        saved,
                    )?;
                }
                true
            }
            Value::Message { type_name, fields } if type_name == ty => {
                let schema = self
                    .code
                    .schemas
                    .get(ty)
                    .context("ProtocolMismatch: unknown message")?;
                ensure!(
                    schema.len() == fields.len(),
                    "ProtocolMismatch: message fields"
                );
                for (k, t) in schema {
                    self.validate_value(
                        fields.get(k).context("ProtocolMismatch: missing field")?,
                        t,
                        depth + 1,
                        saved,
                    )?;
                }
                true
            }
            _ => false,
        };
        ensure!(ok, "ProtocolMismatch: expected {ty}");
        Ok(())
    }
    fn restore(&mut self) -> Result<()> {
        ensure!(
            self.state.actors.contains_key("main")
                && self.state.actors.len() <= self.cfg.max_actors
                && self.state.next_id > 0
                && self.state.next_event > 0,
            "invalid checkpoint actor table"
        );
        let mut retained = 0usize;
        let now = self.now();
        for t in &mut self.state.timers {
            if t.real {
                t.due = t.due.checked_add(now).context("timer overflow")?;
            }
        }
        let mut used_ids = BTreeSet::new();
        let mut watchers = 0usize;
        for (k, a) in &self.state.actors {
            if k == "main" {
                ensure!(a.kind == "main", "invalid checkpoint entry actor");
            } else {
                let (kind, suffix) = k.rsplit_once('#').context("invalid actor ID")?;
                let n: u64 = suffix.parse().context("invalid actor ID")?;
                ensure!(
                    kind == a.kind
                        && kind != "$functions"
                        && n > 0
                        && n < self.state.next_id
                        && suffix == n.to_string()
                        && used_ids.insert(n),
                    "invalid checkpoint actor ID"
                );
            }
            watchers += a.watchers.len();
            ensure!(watchers <= self.cfg.max_pending, "Full: checkpoint watches");
            ensure!(
                self.code.defs.contains_key(&a.kind),
                "checkpoint actor definition missing"
            );
            ensure!(
                a.watchers
                    .iter()
                    .all(|id| self.state.actors.contains_key(id)),
                "dangling watcher"
            );
            let schema = &self.code.field_types[&a.kind];
            // A failed constructor stops the actor before committing any fields.
            if a.stopped.is_none() || !a.fields.is_empty() {
                ensure!(
                    schema.len() == a.fields.len(),
                    "invalid checkpoint field count"
                );
                for (name, ty) in schema {
                    self.validate_value(
                        a.fields.get(name).context("missing checkpoint field")?,
                        ty,
                        0,
                        true,
                    )?;
                }
            }
            for v in a.fields.values() {
                check_storable(v, &self.state.actors)?;
            }
            retained = retained
                .checked_add(fields_size(&a.fields))
                .context("checkpoint state too large")?;
            self.slots.insert(k.clone(), Slot::default());
        }
        ensure!(
            self.state.timers.len() <= self.cfg.max_pending,
            "Full: timers"
        );
        for t in &self.state.timers {
            ensure!(self.state.actors.contains_key(&t.target), "dangling timer");
            ensure!(
                t.sequence > 0 && t.sequence < self.state.next_id && used_ids.insert(t.sequence),
                "invalid checkpoint timer ID"
            );
            let target = &self.state.actors[&t.target];
            let Value::Message { type_name, .. } = &t.message else {
                bail!("invalid timer message")
            };
            ensure!(
                target.stopped.is_none()
                    && self.code.schemas.contains_key(type_name)
                    && self
                        .code
                        .routes
                        .contains_key(&(target.kind.clone(), type_name.clone())),
                "invalid checkpoint timer route"
            );
            self.validate_value(&t.message, type_name, 0, true)?;
            check_storable(&t.message, &self.state.actors)?;
            retained = retained
                .checked_add(actor::measure(&t.message))
                .context("checkpoint too large")?;
        }
        self.reserve(retained)
    }
    fn ready(&mut self, id: &str) {
        let s = self.slots.get_mut(id).unwrap();
        if s.ready.is_none()
            && !s.worker
            && s.waiting.is_none()
            && (s.turn.is_some() || !s.mailbox.is_empty())
            && self.state.actors[id].stopped.is_none()
        {
            s.ready = Some(Instant::now());
            self.ready.push_back(id.into());
        }
    }
    fn spawn(&mut self, id: String, kind: String, args: Vec<Value>, parent: u64) -> Result<()> {
        ensure!(
            self.state.actors.len() < self.cfg.max_actors,
            "Full: actors"
        );
        ensure!(
            self.code.defs.contains_key(&kind) && kind != "$functions",
            "unknown actor {kind}"
        );
        let has_init = self.code.defs[&kind].contains_key("$init");
        let rng = actor::next_random(self.state.seed.wrapping_add(self.state.next_id));
        self.state.actors.insert(
            id.clone(),
            SavedActor {
                kind,
                fields: BTreeMap::new(),
                rng,
                stopped: None,
                watchers: BTreeSet::new(),
            },
        );
        self.slots.insert(id.clone(), Slot::default());
        if has_init {
            self.enqueue(&id, "$init".into(), args, None, parent, true)?;
        }
        Ok(())
    }
    fn enqueue(
        &mut self,
        target: &str,
        method: String,
        args: Vec<Value>,
        reply: Option<u64>,
        parent: u64,
        control: bool,
    ) -> Result<()> {
        ensure!(
            self.state
                .actors
                .get(target)
                .is_some_and(|a| a.stopped.is_none()),
            "DestinationStopped"
        );
        let s = &self.slots[target];
        let bytes = args
            .iter()
            .fold(0usize, |n, v| n.saturating_add(actor::measure(v)));
        if !control {
            ensure!(
                s.normal < self.cfg.mailbox
                    && s.bytes.saturating_add(bytes) <= self.cfg.mailbox_bytes,
                "Full: mailbox"
            );
        }
        if control {
            ensure!(
                self.controls
                    < self
                        .cfg
                        .max_pending
                        .saturating_mul(4)
                        .saturating_add(self.cfg.max_actors.saturating_mul(2)),
                "Full: control"
            );
        }
        self.reserve(bytes)?;
        let event = self.trace(target, parent, "enqueue", &method, None)?;
        let s = self.slots.get_mut(target).unwrap();
        if control {
            self.controls += 1
        } else {
            s.normal += 1;
            s.bytes += bytes
        }
        s.mailbox.push_back(Envelope {
            method,
            args,
            reply,
            event,
            bytes,
            control,
        });
        self.ready(target);
        Ok(())
    }
    fn route(
        &mut self,
        target: &str,
        msg: Value,
        reply: Option<u64>,
        parent: u64,
        control: bool,
    ) -> Result<()> {
        let a = self
            .state
            .actors
            .get(target)
            .context("DestinationStopped")?;
        ensure!(a.stopped.is_none(), "DestinationStopped");
        let Value::Message { type_name, .. } = &msg else {
            bail!("ProtocolMismatch: expected message")
        };
        ensure!(
            control || !matches!(type_name.as_str(), "TaskResult" | "ActorStopped"),
            "ProtocolMismatch: reserved message"
        );
        let method = self
            .code
            .routes
            .get(&(a.kind.clone(), type_name.clone()))
            .context("ProtocolMismatch: no matching handler")?
            .clone();
        self.enqueue(target, method, vec![msg], reply, parent, control)
    }
    fn pop(&mut self, id: &str) -> Result<Job> {
        let s = self.slots.get_mut(id).unwrap();
        let wait = s.ready.take().unwrap().elapsed();
        self.dispatches += 1;
        self.max_ready_wait_us = self.max_ready_wait_us.max(wait.as_micros() as u64);
        self.ready_wait_ns = self.ready_wait_ns.saturating_add(wait.as_nanos() as u64);
        let turn = if let Some(t) = s.turn.take() {
            t
        } else {
            let env = s.mailbox.pop_front().unwrap();
            if env.control {
                self.controls -= 1
            } else {
                s.normal -= 1;
                s.bytes -= env.bytes
            }
            self.cap_bytes -= env.bytes;
            s.active = true;
            s.parent = env.event;
            s.reply = env.reply;
            let a = &self.state.actors[id];
            let h = self.code.function(&a.kind, &env.method)?;
            Turn::new(
                a.kind.clone(),
                h,
                env.args,
                a.fields.clone(),
                self.cfg.max_bytes,
            )?
        };
        s.worker = true;
        self.busy += 1;
        Ok(Job {
            id: id.into(),
            turn,
        })
    }
    fn drain(&mut self) -> Result<()> {
        self.drive(None)
    }
    fn drive(&mut self, mut paced: Option<&mut crate::ingress::Paced>) -> Result<()> {
        loop {
            ensure!(
                self.start.elapsed() < Duration::from_millis(self.cfg.timeout_ms),
                "UnsafeCheckpoint: DeadlineExceeded before quiescence"
            );
            if let Some(source) = paced.as_deref_mut() {
                while let Some(event) = source.pop_due() {
                    self.state.sim_time = event.at;
                    self.fire_timers()?;
                    self.input(event)?;
                }
                self.state.sim_time = source.now();
            }
            self.fire_timers()?;
            self.deadlines()?;
            while self.busy < self.cfg.workers {
                let Some(id) = self.ready.pop_front() else {
                    break;
                };
                if self.state.actors[&id].stopped.is_some() {
                    continue;
                }
                let job = self.pop(&id)?;
                self.workers
                    .send
                    .try_send(job)
                    .map_err(|_| anyhow!("actor worker unavailable"))?;
            }
            if self.busy == 0 && self.ready.is_empty() {
                if self.cfg.deterministic {
                    if let Some((&id, _)) = self.working.first_key_value() {
                        if let Some((generation, outcome)) = self.results.remove(&id) {
                            self.computed(id, generation, outcome)?;
                            continue;
                        }
                    }
                }
                if self.working.is_empty() && self.tasks.is_empty() {
                    if let Some(due) = self
                        .asks
                        .values()
                        .filter(|a| a.result.is_none())
                        .map(|a| a.due)
                        .min()
                    {
                        if self.cfg.deterministic {
                            let next = self
                                .state
                                .timers
                                .iter()
                                .map(|t| t.due)
                                .min()
                                .unwrap_or(due)
                                .min(due);
                            self.state.sim_time = self.state.sim_time.max(next);
                            continue;
                        }
                    } else if paced.as_ref().and_then(|p| p.next_wait()).is_none() {
                        return Ok(());
                    }
                }
            }
            let mut wait = self.next_wait();
            if let Some(source) = paced.as_ref() {
                if let Some(next) = source.next_wait() {
                    wait = wait.min(next);
                }
                if let Some(due) = self
                    .state
                    .timers
                    .iter()
                    .filter(|t| !t.real)
                    .map(|t| t.due)
                    .min()
                {
                    wait = wait.min(Duration::from_millis(due.saturating_sub(source.now())));
                }
            }
            match self.recv.recv_timeout(wait) {
                Ok(Delivery::Slice { id, turn, action }) => {
                    self.busy -= 1;
                    self.slots.get_mut(&id).unwrap().worker = false;
                    if self.state.actors[&id].stopped.is_some() {
                        continue;
                    }
                    let r = self.slice(&id, turn, action);
                    if let Err(e) = r {
                        self.fail(&id, e.to_string())?;
                    }
                }
                Ok(Delivery::Computed {
                    transferred,
                    id,
                    generation,
                    outcome,
                }) => {
                    self.bytes_transferred = self.bytes_transferred.saturating_add(transferred);
                    if self.cfg.deterministic {
                        if generation == self.cfg.generation && self.working.contains_key(&id) {
                            self.results.entry(id).or_insert((generation, outcome));
                        }
                    } else {
                        self.computed(id, generation, outcome)?;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => (),
                Err(_) => bail!("worker pools closed"),
            }
        }
    }
    fn next_wait(&self) -> Duration {
        let now = self.now();
        let max = Duration::from_millis(self.cfg.timeout_ms).saturating_sub(self.start.elapsed());
        if self.cfg.deterministic {
            return max;
        }
        let due = self
            .asks
            .values()
            .filter(|a| a.result.is_none())
            .map(|a| a.due)
            .chain(self.tasks.values().filter(|t| !t.terminal).map(|t| t.due))
            .chain(self.state.timers.iter().filter(|t| t.real).map(|t| t.due))
            .min();
        due.map_or(max, |d| {
            Duration::from_millis(d.saturating_sub(now)).min(max)
        })
    }
    fn slice(&mut self, id: &str, mut turn: Turn, action: Result<Action>) -> Result<()> {
        let slot = self.slots.get_mut(id).unwrap();
        self.cap_bytes -= std::mem::take(&mut slot.frame_bytes);
        let parent = slot.parent;
        match action? {
            Action::Yield => {}
            Action::Return(v) => {
                let old = fields_size(&self.state.actors[id].fields);
                let new = fields_size(&turn.fields);
                if new > old {
                    self.reserve(new - old)?
                } else {
                    self.cap_bytes -= old - new
                };
                self.state.actors.get_mut(id).unwrap().fields = turn.fields;
                self.trace(id, parent, "return", "ok", None)?;
                let slot = self.slots.get_mut(id).unwrap();
                slot.active = false;
                if let Some(r) = slot.reply.take() {
                    self.resolve(r, Ok(v))?;
                }
                // Futures are scoped to a handler. Release unconsumed outcomes and invalidate remaining registrations.
                self.release_asks(id);
                self.ready(id);
                return Ok(());
            }
            Action::Call { name, args, result } => {
                if let Some(v) = self.effect(id, &name, &args, result, parent)? {
                    turn.write(result, v)?;
                }
            }
        }
        if self.state.actors[id].stopped.is_none() {
            let bytes = turn.bytes();
            self.reserve(bytes)?;
            let s = self.slots.get_mut(id).unwrap();
            s.frame_bytes = bytes;
            s.turn = Some(turn);
            self.ready(id);
        }
        Ok(())
    }
    fn effect(
        &mut self,
        owner: &str,
        name: &str,
        args: &[Value],
        dest: Option<usize>,
        parent: u64,
    ) -> Result<Option<Value>> {
        use Value::*;
        let unit = ConstInt(0);
        let value = match (name, args) {
            ("print" | "println", [v]) => {
                let mut text = actor::display(v)?;
                if name == "println" {
                    text.push('\n');
                }
                self.output_bytes = self
                    .output_bytes
                    .checked_add(text.len() + 32)
                    .context("Full: outputs")?;
                ensure!(self.output_bytes <= self.cfg.max_bytes, "Full: outputs");
                self.trace(owner, parent, "output", &text, None)?;
                self.outputs.push(text);
                unit
            }
            ("spawn", [ConstString(kind), args @ ..]) => {
                let id = format!("{kind}#{}", self.id()?);
                self.spawn(id.clone(), kind.clone(), args.to_vec(), parent)?;
                ActorRef(id)
            }
            ("selfRef", []) => ActorRef(owner.into()),
            ("send" | "trySend", [ActorRef(target), message]) => {
                let result = self.route(target, message.clone(), None, parent, false);
                if name == "trySend"
                    && result
                        .as_ref()
                        .is_err_and(|e| e.to_string().starts_with("Full:"))
                {
                    ConstBool(false)
                } else {
                    result?;
                    ConstBool(true)
                }
            }
            ("ask" | "askAsync", [ActorRef(target), msg, ..]) => {
                ensure!(
                    args.len() == if name == "ask" { 2 } else { 3 },
                    "invalid ask arity"
                );
                ensure!(self.asks.len() < self.cfg.max_pending, "Full: asks");
                let id = self.id()?;
                let budget = if args.len() == 2 {
                    30000
                } else {
                    actor::int(&args[2])?.try_into()?
                };
                let due = self
                    .now()
                    .checked_add(budget)
                    .context("deadline overflow")?;
                self.asks.insert(
                    id,
                    Ask {
                        parent,
                        sync: name == "ask",
                        bytes: 0,
                        owner: owner.into(),
                        target: target.clone(),
                        due,
                        result: None,
                    },
                );
                let result = if target == owner && name == "ask" {
                    Err("SelfWait".into())
                } else if budget == 0 {
                    Err("DeadlineExceeded".into())
                } else {
                    self.route(target, msg.clone(), Some(id), parent, false)
                        .map_err(|e| e.to_string())
                };
                if let Err(e) = result {
                    self.resolve(id, Err(e))?;
                }
                if name == "ask" {
                    return self.wait(owner, id, dest, false);
                } else {
                    Future(id)
                }
            }
            ("await" | "awaitResult", [Future(id)]) => {
                return self.wait(owner, *id, dest, name == "awaitResult")
            }
            ("cancelAsk", [Future(id)]) => {
                let active = self
                    .asks
                    .get(id)
                    .is_some_and(|a| a.owner == owner && a.result.is_none());
                if active {
                    self.resolve(*id, Err("Cancelled".into()))?;
                }
                ConstBool(
                    active
                        && self.asks.get(id).is_some_and(
                            |a| matches!(a.result.as_ref(),Some(Err(e)) if e=="Cancelled"),
                        ),
                )
            }
            ("ownerGeneration", []) => ConstInt(self.cfg.generation as i64),
            ("wallMillis", []) => ConstInt(if self.cfg.deterministic {
                self.state.sim_time as i64
            } else {
                SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as i64
            }),
            ("monoMillis", []) => ConstInt(self.now() as i64),
            ("simTime", []) => ConstInt(self.state.sim_time as i64),
            ("randomInt", []) => {
                let a = self.state.actors.get_mut(owner).unwrap();
                a.rng = actor::next_random(a.rng);
                ConstInt(a.rng as i64)
            }
            ("isStopped", [ActorRef(id)]) => ConstBool(
                self.state
                    .actors
                    .get(id)
                    .is_none_or(|a| a.stopped.is_some()),
            ),
            ("stopActor", [ActorRef(id)]) => {
                self.stop(id, "Stopped")?;
                unit
            }
            ("watch", [ActorRef(id)]) => {
                let a = self.state.actors.get(id).context("DestinationStopped")?;
                if let Some(reason) = a.stopped.clone() {
                    self.notify_stop(owner, id, &reason, parent)?
                } else if !a.watchers.contains(owner) {
                    ensure!(
                        self.state
                            .actors
                            .values()
                            .map(|a| a.watchers.len())
                            .sum::<usize>()
                            < self.cfg.max_pending,
                        "Full: watchers"
                    );
                    self.state
                        .actors
                        .get_mut(id)
                        .unwrap()
                        .watchers
                        .insert(owner.into());
                }
                unit
            }
            ("afterSim" | "afterReal", [ActorRef(target), message, ms]) => {
                ensure!(
                    self.state.timers.len() < self.cfg.max_pending,
                    "Full: timers"
                );
                ensure!(
                    self.state
                        .actors
                        .get(target)
                        .is_some_and(|a| a.stopped.is_none()),
                    "DestinationStopped"
                );
                let delay = u64::try_from(actor::int(ms)?)?;
                let real = name == "afterReal";
                let base = if real {
                    self.now()
                } else {
                    self.state.sim_time
                };
                let due = base.checked_add(delay).context("deadline overflow")?;
                let sequence = self.id()?;
                self.reserve(actor::measure(message))?;
                self.state.timers.push(Timer {
                    parent_event: parent,
                    real,
                    due,
                    sequence,
                    target: target.clone(),
                    message: message.clone(),
                });
                unit
            }
            (
                "task",
                [ConstString(op), Buffer(a), Buffer(b), input, state, model, budget, ConstString(place), seed @ ..],
            ) => {
                ensure!(
                    seed.len() <= 1 && (op != "samplePair" || !seed.is_empty()),
                    "ProtocolMismatch: samplePair requires an explicit seed"
                );
                let seed = seed.first().map(actor::int).transpose()?.unwrap_or(0) as u64;
                let id = self.submit(
                    owner,
                    op,
                    a,
                    b,
                    [actor::int(input)?, actor::int(state)?, actor::int(model)?],
                    u64::try_from(actor::int(budget)?)?,
                    place,
                    seed,
                    parent,
                )?;
                ConstInt(id as i64)
            }
            ("cancelTask", [id]) => {
                let id = actor::int(id)? as u64;
                let active = self
                    .tasks
                    .get(&id)
                    .is_some_and(|t| t.owner == owner && !t.terminal);
                if active {
                    self.publish(id, Err("Cancelled".into()))?;
                }
                ConstBool(active)
            }
            _ => bail!("unknown IO operation or invalid arguments: {name}"),
        };
        Ok(Some(value))
    }
    fn wait(
        &mut self,
        owner: &str,
        id: u64,
        dest: Option<usize>,
        tagged: bool,
    ) -> Result<Option<Value>> {
        let a = self
            .asks
            .get_mut(&id)
            .context("unknown or expired future")?;
        ensure!(owner == a.owner, "future belongs to another actor");
        if a.target == owner && a.result.is_none() {
            a.result = Some(Err("SelfWait".into()));
        }
        match a.result.clone() {
            Some(v) => {
                if a.sync {
                    self.cap_bytes -= self.asks.remove(&id).unwrap().bytes;
                }
                Ok(Some(ask_value(v, tagged)?))
            }
            None => {
                self.slots.get_mut(owner).unwrap().waiting = Some((id, dest, tagged));
                Ok(None)
            }
        }
    }
    fn resolve(&mut self, id: u64, result: Result<Value, String>) -> Result<()> {
        let Some(a) = self.asks.get(&id) else {
            return Ok(());
        };
        if a.result.is_some() {
            return Ok(());
        }
        let result = if self.now() >= a.due {
            Err("DeadlineExceeded".to_string())
        } else {
            result
        };
        let owner = a.owner.clone();
        let parent = a.parent;
        let bytes = result.as_ref().map(actor::measure).unwrap_or(0);
        let (result, bytes) = if self.reserve(bytes).is_err() {
            (Err("Full: ask result".into()), 0)
        } else {
            (result, bytes)
        };
        self.trace(
            &owner,
            parent,
            "ask_result",
            result.as_ref().map(|_| "ok").unwrap_or_else(|e| e.as_str()),
            None,
        )?;
        let a = self.asks.get_mut(&id).unwrap();
        a.bytes = bytes;
        a.result = Some(result.clone());
        if let Some((wanted, dest, tagged)) = self.slots[&owner].waiting {
            if id == wanted {
                if a.sync {
                    self.cap_bytes -= self.asks.remove(&id).unwrap().bytes;
                }
                let s = self.slots.get_mut(&owner).unwrap();
                s.waiting = None;
                match ask_value(result, tagged) {
                    Ok(v) => {
                        let turn = s.turn.as_mut().context("missing parked handler")?;
                        turn.write(dest, v)?;
                        let old = std::mem::take(&mut s.frame_bytes);
                        let new = turn.bytes();
                        self.cap_bytes -= old;
                        if let Err(e) = self.reserve(new) {
                            self.fail(&owner, e.to_string())?;
                            return Ok(());
                        }
                        self.slots.get_mut(&owner).unwrap().frame_bytes = new;
                    }
                    Err(e) => {
                        self.fail(&owner, e.to_string())?;
                        return Ok(());
                    }
                }
                self.ready(&owner);
            }
        }

        Ok(())
    }
    fn release_asks(&mut self, owner: &str) {
        self.asks.retain(|_, a| {
            if a.owner == owner {
                self.cap_bytes -= a.bytes;
                false
            } else {
                true
            }
        });
    }
    fn submit(
        &mut self,
        owner: &str,
        op: &str,
        a: &Buffer,
        b: &Buffer,
        versions: [i64; 3],
        budget: u64,
        place: &str,
        seed: u64,
        parent: u64,
    ) -> Result<u64> {
        ensure!(
            self.tasks.len() < self.cfg.max_pending
                && self.working.len() < self.cfg.max_pending
                && self.controls < self.cfg.max_pending,
            "Full: tasks"
        );
        let due = self
            .now()
            .checked_add(budget)
            .context("deadline overflow")?;
        let id = self.id()?;
        let mut endpoints = self.cfg.remotes.clone();
        match place {
            "local" => endpoints.clear(),
            "configured" | "remote" => {
                if place == "remote" {
                    ensure!(!endpoints.is_empty(), "ProtocolMismatch: no remote workers");
                }
                if !endpoints.is_empty() {
                    let n = endpoints.len();
                    endpoints.rotate_left((id as usize - 1) % n);
                }
            }
            s if s.starts_with("remote:") => {
                let idx = s[7..].parse::<usize>()?;
                ensure!(idx < endpoints.len(), "ProtocolMismatch: no such worker");
                endpoints.rotate_left(idx);
            }
            _ => bail!("ProtocolMismatch: unknown placement {place}"),
        }
        let expected = a.bytes().max(8);
        let reservation = expected.checked_add(1024).context("Full: task output")?;
        let input_bytes = a
            .bytes()
            .checked_add(b.bytes())
            .context("Full: task input")?;
        self.reserve(reservation.checked_add(input_bytes).context("Full: task")?)?;
        let task = Task {
            owner: owner.into(),
            generation: self.cfg.generation,
            input: versions[0],
            state: versions[1],
            model: versions[2],
            parent,
            due,
            reserved: reservation,
            terminal: false,
        };
        let eid = self.trace(owner, parent, "task_submit", op, Some((id, &task)))?;
        self.tasks.insert(
            id,
            Task {
                parent: eid,
                ..task
            },
        );
        if budget == 0 || versions[2] != self.cfg.model_version {
            self.cap_bytes -= input_bytes;
            self.publish(
                id,
                Err(if budget == 0 {
                    "DeadlineExceeded"
                } else {
                    "ProtocolMismatch"
                }
                .into()),
            )?;
            return Ok(id);
        }
        let cpu_budget = if self.cfg.deterministic && endpoints.is_empty() {
            self.cfg.timeout_ms
        } else {
            budget
        };
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(cpu_budget.min(self.cfg.timeout_ms)))
            .context("task deadline overflow")?;
        let req = TaskRequest {
            seed,
            owner: owner.into(),
            generation: self.cfg.generation,
            task_id: id,
            input_version: versions[0],
            state_version: versions[1],
            model_version: versions[2],
            operation: op.into(),
            a: a.clone(),
            b: b.clone(),
            budget_ms: cpu_budget,
            code_version: compute::CODE_VERSION.into(),
        };
        self.compute
            .send
            .try_send(Work {
                req,
                endpoints,
                deadline,
            })
            .map_err(|_| anyhow!("Full: compute queue"))?;
        self.working.insert(id, input_bytes);
        Ok(id)
    }
    fn computed(
        &mut self,
        id: u64,
        generation: u64,
        outcome: Result<compute::Execution, String>,
    ) -> Result<()> {
        if generation != self.cfg.generation {
            return Ok(());
        }
        let Some(bytes) = self.working.remove(&id) else {
            return Ok(());
        };
        self.cap_bytes -= bytes;
        let Some(task) = self.tasks.get(&id).cloned() else {
            return Ok(());
        };
        if task.terminal {
            self.tasks.remove(&id);
            return Ok(());
        }
        let expired = self.now() >= task.due;
        let outcome = match outcome {
            Ok(ex) => {
                if ex.sent_bytes + ex.received_bytes > 0 {
                    self.trace(
                        &task.owner,
                        task.parent,
                        "worker",
                        &format!(
                            "{} pid={} attempt={} sent={} received={}",
                            ex.worker_id, ex.pid, ex.attempt, ex.sent_bytes, ex.received_bytes
                        ),
                        Some((id, &task)),
                    )?;
                }
                Ok(ex.output)
            }
            Err(e) => Err(if e == "Deadline" {
                "DeadlineExceeded".into()
            } else {
                e
            }),
        };
        self.publish(
            id,
            if expired {
                Err("DeadlineExceeded".into())
            } else {
                outcome
            },
        )
    }
    fn publish(&mut self, id: u64, result: Result<Buffer, String>) -> Result<()> {
        let Some(t) = self.tasks.get_mut(&id) else {
            return Ok(());
        };
        if t.terminal {
            return Ok(());
        }
        t.terminal = true;
        let t = t.clone();
        self.cap_bytes -= t.reserved;
        if !self.working.contains_key(&id) {
            self.tasks.remove(&id);
        }
        if t.generation != self.cfg.generation || self.state.actors[&t.owner].stopped.is_some() {
            return Ok(());
        }
        let (value, error) = match result {
            Ok(b) => (b, String::new()),
            Err(e) => (Buffer::f64(1, 1, vec![0.])?, e),
        };
        let event = self.trace(
            &t.owner,
            t.parent,
            "task_result",
            if error.is_empty() { "ok" } else { &error },
            Some((id, &t)),
        )?;
        let msg = message(
            "TaskResult",
            [
                ("id", Value::ConstInt(id as i64)),
                ("generation", Value::ConstInt(t.generation as i64)),
                ("inputVersion", Value::ConstInt(t.input)),
                ("stateVersion", Value::ConstInt(t.state)),
                ("modelVersion", Value::ConstInt(t.model)),
                ("value", Value::Buffer(value)),
                ("error", Value::ConstString(error)),
            ],
        );
        self.route(&t.owner, msg, None, event, true)
    }
    fn deadlines(&mut self) -> Result<()> {
        let now = self.now();
        let expired = self
            .asks
            .iter()
            .filter(|(_, a)| a.result.is_none() && a.due <= now)
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        for id in expired {
            self.resolve(id, Err("DeadlineExceeded".into()))?;
        }
        let expired = self
            .tasks
            .iter()
            .filter(|(_, t)| !t.terminal && t.due <= now)
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        for id in expired {
            self.publish(id, Err("DeadlineExceeded".into()))?;
        }
        Ok(())
    }
    fn fire_timers(&mut self) -> Result<()> {
        let now = self.now();
        let sim = self.state.sim_time;
        let mut due = vec![];
        self.state.timers.retain(|t| {
            if t.due <= if t.real { now } else { sim } {
                due.push(t.clone());
                false
            } else {
                true
            }
        });
        due.sort_by_key(|t| (t.due, t.sequence));
        for t in due {
            self.cap_bytes -= actor::measure(&t.message);
            self.route(&t.target, t.message, None, t.parent_event, false)?;
        }
        Ok(())
    }
    fn notify_stop(&mut self, owner: &str, target: &str, reason: &str, parent: u64) -> Result<()> {
        let msg = message(
            "ActorStopped",
            [
                ("actor", Value::ConstString(target.into())),
                ("reason", Value::ConstString(reason.into())),
            ],
        );
        self.route(owner, msg, None, parent, true)
    }
    fn stop(&mut self, target: &str, reason: &str) -> Result<()> {
        let a = self
            .state
            .actors
            .get_mut(target)
            .context("DestinationStopped")?;
        if a.stopped.is_some() {
            return Ok(());
        }
        a.stopped = Some(reason.into());
        let watchers = std::mem::take(&mut a.watchers);
        for subject in self.state.actors.values_mut() {
            subject.watchers.remove(target);
        }
        let s = self.slots.get_mut(target).unwrap();
        self.cap_bytes -= std::mem::take(&mut s.frame_bytes);
        s.turn = None;
        s.active = false;
        s.waiting = None;
        s.ready = None;
        for env in s.mailbox.drain(..) {
            self.cap_bytes -= env.bytes;
            if env.control {
                self.controls -= 1
            }
        }
        s.bytes = 0;
        s.normal = 0;
        let parent = s.parent;
        let event = self.trace(target, parent, "stop", reason, None)?;
        self.release_asks(target);
        self.state.timers.retain(|t| {
            if t.target == target {
                self.cap_bytes -= actor::measure(&t.message);
                false
            } else {
                true
            }
        });
        let pending = self
            .asks
            .iter()
            .filter(|(_, a)| a.target == target && a.result.is_none())
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        for id in pending {
            self.resolve(
                id,
                Err(if reason == "Stopped" {
                    "DestinationStopped".into()
                } else {
                    format!("HandlerFailed: {reason}")
                }),
            )?;
        }
        let pending = self
            .tasks
            .iter()
            .filter(|(_, t)| t.owner == target && !t.terminal)
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        for id in pending {
            self.publish(id, Err("DestinationStopped".into()))?;
        }
        for owner in watchers {
            if self.state.actors[&owner].stopped.is_none() {
                self.notify_stop(&owner, target, reason, event)?;
            }
        }
        Ok(())
    }
    fn fail(&mut self, id: &str, reason: String) -> Result<()> {
        self.stop(id, &reason)?;
        if id == "main" {
            bail!("HandlerFailed: {reason}");
        }
        Ok(())
    }
}
fn generic_args<'a>(ty: &'a str, name: &str, count: usize) -> Result<Vec<&'a str>> {
    let inner = ty
        .strip_prefix(name)
        .and_then(|s| s.strip_prefix('<'))
        .and_then(|s| s.strip_suffix('>'))
        .context("ProtocolMismatch: wrong type constructor")?;
    let mut args = Vec::with_capacity(count);
    let mut start = 0;
    let mut depth = 0u32;
    for (i, c) in inner.char_indices() {
        match c {
            '<' => depth += 1,
            '>' => depth = depth.checked_sub(1).context("invalid type expression")?,
            ',' if depth == 0 => {
                args.push(&inner[start..i]);
                start = i + 1;
            }
            _ => (),
        }
    }
    args.push(&inner[start..]);
    ensure!(
        depth == 0 && args.len() == count && args.iter().all(|a| !a.is_empty()),
        "invalid type arguments"
    );
    Ok(args)
}

fn ask_value(result: Result<Value, String>, tagged: bool) -> Result<Value> {
    match result {
        Ok(v) => Ok(if tagged { actor::tag("ok", Some(v)) } else { v }),
        Err(e) if tagged => Ok(actor::tag("err", Some(Value::ConstString(e)))),
        Err(e) => bail!("{e}"),
    }
}
fn fields_size(f: &Fields) -> usize {
    f.iter().fold(0usize, |n, (k, v)| {
        n.saturating_add(k.len()).saturating_add(actor::measure(v))
    })
}
fn message<const N: usize>(name: &str, fields: [(&str, Value); N]) -> Value {
    Value::Message {
        type_name: name.into(),
        fields: fields
            .into_iter()
            .map(|(k, v)| (k.into(), Box::new(v)))
            .collect(),
    }
}
fn check_storable(v: &Value, actors: &BTreeMap<String, SavedActor>) -> Result<()> {
    match v {
        Value::Future(_) | Value::Local(_) => bail!("UnsupportedHandle"),
        Value::ActorRef(id) => ensure!(actors.contains_key(id), "dangling actor reference"),
        Value::List(l) => {
            for v in l {
                check_storable(v, actors)?
            }
        }
        Value::Set(s) => {
            for v in s {
                check_storable(v, actors)?
            }
        }
        Value::Map(m) => {
            for (k, v) in m {
                check_storable(k, actors)?;
                check_storable(v, actors)?;
            }
        }
        Value::Message { fields, .. } => {
            for v in fields.values() {
                check_storable(v, actors)?;
            }
        }
        Value::Entry(k, v) => {
            check_storable(k, actors)?;
            check_storable(v, actors)?;
        }
        _ => (),
    };
    Ok(())
}
