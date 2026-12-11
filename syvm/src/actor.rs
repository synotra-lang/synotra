use crate::bytecode::*;
use anyhow::{anyhow, bail, ensure, Context, Result};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

pub(crate) type Fields = BTreeMap<String, Value>;

pub(crate) struct Code {
    pub defs: HashMap<String, HashMap<String, Arc<IrHandler>>>,
    pub field_types: HashMap<String, BTreeMap<String, String>>,
    pub routes: HashMap<(String, String), String>,
    pub schemas: BTreeMap<String, Vec<(String, String)>>,
}
impl Code {
    pub fn new(program: IrProgram) -> Result<Self> {
        let mut defs = HashMap::new();
        let mut routes = HashMap::new();
        let mut field_types = HashMap::new();
        for a in program.actors {
            field_types.insert(a.name.clone(), a.field_types);
            let mut methods = HashMap::new();
            // Older .syi files did not carry a schema or synthesized initializer.
            let legacy =
                program.messages.is_empty() && !a.handlers.iter().any(|h| h.name == "$init");
            for h in a.handlers {
                if h.params.len() == 1 && !h.name.starts_with('$') && a.name != "$functions" {
                    let ty = &h.params[0].1;
                    if program.messages.contains_key(ty)
                        || matches!(ty.as_str(), "TaskResult" | "ActorStopped")
                        || legacy
                            && !matches!(
                                ty.as_str(),
                                "Int"
                                    | "String"
                                    | "Bool"
                                    | "Float32"
                                    | "Float64"
                                    | "Buffer"
                                    | "Unit"
                            )
                    {
                        ensure!(
                            routes
                                .insert((a.name.clone(), ty.clone()), h.name.clone())
                                .is_none(),
                            "ambiguous handler {} {}",
                            a.name,
                            ty
                        );
                    }
                }
                ensure!(
                    methods.insert(h.name.clone(), Arc::new(h)).is_none(),
                    "duplicate method"
                );
            }
            ensure!(defs.insert(a.name, methods).is_none(), "duplicate actor");
        }
        Ok(Self {
            defs,
            routes,
            schemas: program.messages,
            field_types,
        })
    }
    pub fn function(&self, actor: &str, name: &str) -> Result<Arc<IrHandler>> {
        self.defs
            .get(actor)
            .and_then(|a| a.get(name))
            .cloned()
            .ok_or_else(|| anyhow!("unknown function {actor}.{name}"))
    }
}

struct Frame {
    namespace: String,
    bytes: usize,
    body: Arc<IrHandler>,
    locals: Vec<Value>,
    block: usize,
    pc: usize,
    result: Option<usize>,
}
impl Frame {
    fn new(
        namespace: String,
        body: Arc<IrHandler>,
        args: Vec<Value>,
        result: Option<usize>,
        limit: usize,
    ) -> Result<Self> {
        ensure!(
            body.params.len() == args.len()
                && args.len() <= body.local_count
                && body.local_count <= 1_000_000,
            "invalid frame for {}",
            body.name
        );
        ensure!(
            body.local_count <= limit / std::mem::size_of::<Value>(),
            "Full: frame locals"
        );
        let mut locals = args;
        locals.resize(body.local_count, Value::ConstInt(0));
        let bytes = locals.iter().map(measure).sum::<usize>();
        Ok(Self {
            namespace,
            bytes,
            body,
            locals,
            block: 0,
            pc: 0,
            result,
        })
    }
    fn read(&self, v: &Value) -> Result<Value> {
        match v {
            Value::Local(i) => self
                .locals
                .get(*i)
                .cloned()
                .ok_or_else(|| anyhow!("invalid local {i}")),
            _ => Ok(v.clone()),
        }
    }
    fn args(&self, args: &[Value]) -> Result<Vec<Value>> {
        args.iter().map(|v| self.read(v)).collect()
    }
    fn write(&mut self, index: usize, v: Value) -> Result<()> {
        let slot = self
            .locals
            .get_mut(index)
            .ok_or_else(|| anyhow!("invalid local {index}"))?;
        self.bytes = self
            .bytes
            .saturating_sub(measure(slot))
            .saturating_add(measure(&v));
        *slot = v;
        Ok(())
    }
}

pub(crate) struct Turn {
    pub fields: Fields,
    stack: Vec<Frame>,
}
pub(crate) enum Action {
    Yield,
    Return(Value),
    Call {
        name: String,
        args: Vec<Value>,
        result: Option<usize>,
    },
}
impl Turn {
    pub fn new(
        actor_type: String,
        body: Arc<IrHandler>,
        args: Vec<Value>,
        fields: Fields,
        limit: usize,
    ) -> Result<Self> {
        Ok(Self {
            fields,
            stack: vec![Frame::new(actor_type, body, args, None, limit)?],
        })
    }
    pub fn bytes(&self) -> usize {
        self.stack.iter().fold(
            self.fields
                .iter()
                .map(|(k, v)| k.len() + measure(v))
                .sum::<usize>(),
            |n, f| n.saturating_add(f.bytes),
        )
    }
    pub fn write(&mut self, slot: Option<usize>, value: Value) -> Result<()> {
        if let Some(i) = slot {
            self.stack
                .last_mut()
                .ok_or_else(|| anyhow!("no frame"))?
                .write(i, value)?
        }
        Ok(())
    }
    pub fn step(&mut self, code: &Code, budget: usize, max_bytes: usize) -> Result<Action> {
        for _ in 0..budget {
            ensure!(self.bytes() <= max_bytes, "Full: active frame");
            let f = self
                .stack
                .last_mut()
                .ok_or_else(|| anyhow!("missing frame"))?;
            let body = Arc::clone(&f.body);
            let block = body
                .blocks
                .get(f.block)
                .ok_or_else(|| anyhow!("invalid block {}", f.block))?;
            let Some(i) = block.instrs.get(f.pc) else {
                match &block.terminator {
                    Terminator::Jump(t) => {
                        f.block = *t;
                        f.pc = 0;
                    }
                    Terminator::JumpCond(cond, t, e) => {
                        f.block = if truth(&f.read(cond)?)? { *t } else { *e };
                        f.pc = 0;
                    }
                    Terminator::Return(v) => {
                        let value = v
                            .as_ref()
                            .map(|v| f.read(v))
                            .transpose()?
                            .unwrap_or(Value::ConstInt(0));
                        let dest = f.result;
                        self.stack.pop();
                        if self.stack.is_empty() {
                            return Ok(Action::Return(value));
                        }
                        self.write(dest, value)?;
                    }
                }
                continue;
            };
            f.pc += 1;
            use Instruction::*;
            let (dest, v) = match i {
                Assign(n, v) => (*n, f.read(v)?),
                LoadState { result, field } => (
                    *result,
                    self.fields
                        .get(field)
                        .cloned()
                        .ok_or_else(|| anyhow!("uninitialized state {field}"))?,
                ),
                StoreState { field, value } => {
                    self.fields.insert(field.clone(), f.read(value)?);
                    continue;
                }
                BinOp {
                    result,
                    op,
                    lhs,
                    rhs,
                } => (*result, binary(op, f.read(lhs)?, f.read(rhs)?, max_bytes)?),
                CreateMessage {
                    result,
                    type_name,
                    field_values,
                } => {
                    let fields = field_values
                        .iter()
                        .map(|(k, v)| Ok((k.clone(), Box::new(f.read(v)?))))
                        .collect::<Result<_>>()?;
                    (
                        *result,
                        Value::Message {
                            type_name: type_name.clone(),
                            fields,
                        },
                    )
                }
                GetField {
                    result,
                    target,
                    field_name,
                } => {
                    let Value::Message { fields, .. } = f.read(target)? else {
                        bail!("expected message")
                    };
                    (
                        *result,
                        fields
                            .get(field_name)
                            .ok_or_else(|| anyhow!("unknown field {field_name}"))?
                            .as_ref()
                            .clone(),
                    )
                }
                CallIo { result, func, args } | CallPure { result, func, args } => {
                    let args = f.args(args)?;
                    if matches!(i, CallIo { .. }) && func == "exit" && args.is_empty() {
                        return Ok(Action::Return(Value::ConstInt(0)));
                    }
                    if let Some(v) = pure(func, &args, max_bytes)? {
                        (*result, v)
                    } else if let Some((namespace, h)) =
                        [f.namespace.clone(), "$functions".to_owned()]
                            .into_iter()
                            .find_map(|ns| {
                                code.function(&ns, func).ok().map(|h| (ns.to_owned(), h))
                            })
                    {
                        ensure!(self.stack.len() < 256, "call stack full");
                        self.stack
                            .push(Frame::new(namespace, h, args, Some(*result), max_bytes)?);
                        continue;
                    } else if matches!(i, CallIo { .. }) {
                        return Ok(Action::Call {
                            name: func.clone(),
                            args,
                            result: Some(*result),
                        });
                    } else {
                        bail!("unknown pure function {func}")
                    }
                }
                Spawn {
                    result,
                    actor_type,
                    args,
                } => {
                    let mut values = vec![Value::ConstString(actor_type.clone())];
                    values.extend(f.args(args)?);
                    return Ok(Action::Call {
                        name: "spawn".into(),
                        args: values,
                        result: Some(*result),
                    });
                }
                Send { target, message } => {
                    return Ok(Action::Call {
                        name: "send".into(),
                        args: vec![f.read(target)?, f.read(message)?],
                        result: None,
                    })
                }
                Ask {
                    result,
                    target,
                    message,
                } => {
                    return Ok(Action::Call {
                        name: "ask".into(),
                        args: vec![f.read(target)?, f.read(message)?],
                        result: Some(*result),
                    })
                }
                Exit => return Ok(Action::Return(Value::ConstInt(0))),
                SwLoad {
                    result,
                    collection,
                    index,
                } => {
                    let idx = f.read(&Value::Local(*index))?;
                    (*result, lookup(&f.read(&Value::Local(*collection))?, &idx)?)
                }
                SwStore {
                    collection,
                    index,
                    value,
                } => {
                    let idx = f.read(&Value::Local(*index))?;
                    let val = f.read(&Value::Local(*value))?;
                    let obj = f.locals.get_mut(*collection).context("invalid local")?;
                    let old = measure(obj);
                    match obj {
                        Value::List(l) => {
                            *l.get_mut(index_of(&idx)?)
                                .ok_or_else(|| anyhow!("index out of bounds"))? = val
                        }
                        Value::Map(m) => {
                            m.insert(idx, val);
                        }
                        _ => bail!("expected mutable collection"),
                    };
                    f.bytes = f.bytes - old + measure(obj);
                    continue;
                }
                CallMethod {
                    target,
                    result,
                    method,
                    args,
                } => {
                    let args = f.args(args)?;
                    let obj = f
                        .locals
                        .get_mut(*target)
                        .ok_or_else(|| anyhow!("invalid local"))?;
                    let old = measure(obj);
                    let v = collection(obj, method, &args, max_bytes)?;
                    f.bytes = f.bytes - old + measure(obj);
                    (*result, v)
                }
            };
            f.write(dest, v)?;
        }
        Ok(Action::Yield)
    }
}

pub(crate) fn int(v: &Value) -> Result<i64> {
    if let Value::ConstInt(i) = v {
        Ok(*i)
    } else {
        bail!("expected Int")
    }
}
pub(crate) fn index_of(v: &Value) -> Result<usize> {
    Ok(int(v)?.try_into()?)
}
pub(crate) fn truth(v: &Value) -> Result<bool> {
    match v {
        Value::ConstBool(b) => Ok(*b),
        Value::ConstInt(i) => Ok(*i != 0),
        _ => bail!("expected Bool"),
    }
}
pub(crate) fn number(v: &Value) -> Result<f64> {
    match v {
        Value::ConstInt(i) => Ok(*i as f64),
        Value::ConstFloat32(n) => Ok(f32::from_bits(*n) as f64),
        Value::ConstFloat64(n) => Ok(f64::from_bits(*n)),
        _ => bail!("expected number"),
    }
}
pub(crate) fn display(v: &Value) -> Result<String> {
    match v {
        Value::ConstInt(n) => Ok(n.to_string()),
        Value::ConstBool(b) => Ok(b.to_string()),
        Value::ConstString(s) => Ok(s.clone()),
        Value::ConstFloat32(_) | Value::ConstFloat64(_) => Ok(number(v)?.to_string()),
        Value::ActorRef(s) => Ok(s.clone()),
        _ => bail!("value has no scalar text representation"),
    }
}
pub(crate) fn measure(v: &Value) -> usize {
    32usize.saturating_add(match v {
        Value::Buffer(b) => b.bytes(),
        Value::Message { type_name, fields } => fields.iter().fold(type_name.len(), |s, (k, v)| {
            s.saturating_add(k.len()).saturating_add(measure(v))
        }),
        Value::ConstString(s) | Value::ActorRef(s) => s.len(),
        Value::Entry(k, v) => measure(k).saturating_add(measure(v)),
        Value::List(l) => l.iter().fold(0usize, |s, v| s.saturating_add(measure(v))),
        Value::Map(m) => m.iter().fold(0usize, |s, (k, v)| {
            s.saturating_add(measure(k)).saturating_add(measure(v))
        }),
        Value::Set(s) => s.iter().fold(0usize, |n, v| n.saturating_add(measure(v))),
        _ => 0,
    })
}
fn lookup(v: &Value, idx: &Value) -> Result<Value> {
    match v {
        Value::List(l) => l
            .get(index_of(idx)?)
            .cloned()
            .ok_or_else(|| anyhow!("index out of bounds")),
        Value::Map(m) => m.get(idx).cloned().ok_or_else(|| anyhow!("missing key")),
        _ => bail!("expected collection"),
    }
}
fn binary(op: &str, l: Value, r: Value, max: usize) -> Result<Value> {
    use Value::*;
    if op == "add" && (matches!(l, ConstString(_)) || matches!(r, ConstString(_))) {
        let l = display(&l)?;
        let r = display(&r)?;
        ensure!(l.len().saturating_add(r.len()) <= max, "Full: string");
        return Ok(ConstString(l + &r));
    }
    if let (ConstInt(a), ConstInt(b)) = (&l, &r) {
        let result = match op {
            "add" => a.checked_add(*b),
            "sub" => a.checked_sub(*b),
            "mul" => a.checked_mul(*b),
            "div" => a.checked_div(*b),
            "lt" => return Ok(ConstBool(a < b)),
            "le" => return Ok(ConstBool(a <= b)),
            "gt" => return Ok(ConstBool(a > b)),
            "ge" => return Ok(ConstBool(a >= b)),
            "eq" => return Ok(ConstBool(a == b)),
            "ne" => return Ok(ConstBool(a != b)),
            _ => bail!("unknown operation {op}"),
        };
        return Ok(ConstInt(result.ok_or_else(|| {
            anyhow!("arithmetic overflow or division by zero")
        })?));
    }
    if matches!(l, ConstFloat32(_) | ConstFloat64(_))
        || matches!(r, ConstFloat32(_) | ConstFloat64(_))
    {
        let a = number(&l)?;
        let b = number(&r)?;
        let value = match op {
            "add" => a + b,
            "sub" => a - b,
            "mul" => a * b,
            "div" => a / b,
            "eq" => return Ok(ConstBool(a == b)),
            "ne" => return Ok(ConstBool(a != b)),
            "lt" => return Ok(ConstBool(a < b)),
            "le" => return Ok(ConstBool(a <= b)),
            "gt" => return Ok(ConstBool(a > b)),
            "ge" => return Ok(ConstBool(a >= b)),
            _ => bail!("invalid operation"),
        };
        return Ok(
            if matches!(l, ConstFloat32(_)) && matches!(r, ConstFloat32(_)) {
                ConstFloat32((value as f32).to_bits())
            } else {
                ConstFloat64(value.to_bits())
            },
        );
    }
    match op {
        "eq" => Ok(ConstBool(l == r)),
        "ne" => Ok(ConstBool(l != r)),
        _ => bail!("invalid operands for {op}"),
    }
}
pub(crate) fn tag(name: &str, v: Option<Value>) -> Value {
    Value::Message {
        type_name: format!("${name}"),
        fields: v
            .into_iter()
            .map(|v| ("value".into(), Box::new(v)))
            .collect(),
    }
}
pub(crate) fn next_random(seed: u64) -> u64 {
    seed.wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407)
}
fn pure(name: &str, args: &[Value], limit: usize) -> Result<Option<Value>> {
    use Value::*;
    let value = match (name, args) {
        ("array", data) => List(data.to_vec()),
        ("$iteration", [List(l)]) => List(l.clone()),
        ("$iteration", [Set(s)]) => List(
            sorted_values(s.iter().map(|v| (v, ())))?
                .into_iter()
                .map(|(k, ())| k.clone())
                .collect(),
        ),
        ("List.new", []) => List(Vec::new()),
        ("MutableMap.new", []) => Map(Default::default()),
        ("MutableSet.new", []) => Set(Default::default()),
        ("float32", [x]) => ConstFloat32((number(x)? as f32).to_bits()),
        ("float64", [x]) => ConstFloat64(number(x)?.to_bits()),
        ("buffer32" | "buffer64", [r, c, data @ ..]) => {
            let (rows, cols) = (index_of(r)?, index_of(c)?);
            ensure!(
                rows.checked_mul(cols) == Some(data.len()),
                "Shape: dimensions differ from data"
            );
            ensure!(
                data.len() <= limit / (if name == "buffer32" { 4 } else { 8 }),
                "Full: buffer"
            );
            let b = if name == "buffer32" {
                crate::compute::Buffer::f32(
                    rows,
                    cols,
                    data.iter()
                        .map(|v| Ok(number(v)? as f32))
                        .collect::<Result<_>>()?,
                )
            } else {
                crate::compute::Buffer::f64(
                    rows,
                    cols,
                    data.iter().map(number).collect::<Result<_>>()?,
                )
            }
            .map_err(|e| anyhow!("{}: {e}", e.kind()))?;
            Buffer(b)
        }
        ("getNumber", [Buffer(b), r, c]) => ConstFloat64(
            b.get(index_of(r)?, index_of(c)?)
                .map_err(|e| anyhow!("{}: {e}", e.kind()))?
                .to_bits(),
        ),
        ("randomNext", [seed]) => ConstInt(next_random(int(seed)? as u64) as i64),
        ("some" | "ok" | "err", [x]) => tag(name, Some(x.clone())),
        ("none", []) => tag(name, None),
        ("isSome" | "isOk", [Message { type_name, .. }]) => {
            ConstBool(type_name == if name == "isSome" { "$some" } else { "$ok" })
        }
        ("unwrap" | "errorOf", [Message { type_name, fields }]) => {
            ensure!(
                (name == "errorOf" && type_name == "$err")
                    || (name == "unwrap" && matches!(type_name.as_str(), "$ok" | "$some")),
                "wrong variant"
            );
            *fields
                .get("value")
                .ok_or_else(|| anyhow!("missing payload"))?
                .clone()
        }
        _ => return Ok(None),
    };
    Ok(Some(value))
}

fn collection(obj: &mut Value, method: &str, args: &[Value], max: usize) -> Result<Value> {
    use Value::*;
    let ok = ConstBool(true);
    if matches!(method, "add" | "put" | "putAll" | "addAll") {
        ensure!(
            args.iter()
                .fold(measure(obj), |n, v| n.saturating_add(measure(v)))
                <= max,
            "Full: collection"
        );
    }
    Ok(match (obj, method, args) {
        (List(l), "add", [v]) => {
            l.push(v.clone());
            ok
        }
        (List(l), "addAll", [List(v)]) => {
            l.extend(v.clone());
            ok
        }
        (List(l), "clear", []) => {
            l.clear();
            ok
        }
        (List(l), "isEmpty", []) => ConstBool(l.is_empty()),
        (List(l), "size", []) => ConstInt(l.len() as i64),
        (v, "get", [i]) => lookup(v, i)?,
        (Map(m), "put", [k, v]) => {
            m.insert(k.clone(), v.clone());
            ok
        }
        (Map(m), "remove", [k]) => ConstBool(m.remove(k).is_some()),
        (Map(m), "clear", []) => {
            m.clear();
            ok
        }
        (Map(m), "addAll" | "putAll", [Map(other)]) => {
            m.extend(other.clone());
            ok
        }
        (Map(m), "containsKey", [k]) => ConstBool(m.contains_key(k)),
        (Map(m), "size", []) => ConstInt(m.len() as i64),
        (Map(m), "isEmpty", []) => ConstBool(m.is_empty()),
        (Map(m), "keys" | "values" | "entrySet", []) => {
            let pairs = sorted_values(m.iter())?;
            List(
                pairs
                    .into_iter()
                    .map(|(k, v)| match method {
                        "keys" => k.clone(),
                        "values" => v.clone(),
                        _ => Entry(Box::new(k.clone()), Box::new(v.clone())),
                    })
                    .collect(),
            )
        }
        (Set(s), "add", [v]) => ConstBool(s.insert(v.clone())),
        (Set(s), "remove", [v]) => ConstBool(s.remove(v)),
        (Set(s), "contains", [v]) => ConstBool(s.contains(v)),
        (Set(s), "size", []) => ConstInt(s.len() as i64),
        (Set(s), "values", []) => {
            let v = sorted_values(s.iter().map(|v| (v, ())))?;
            List(v.into_iter().map(|(k, ())| k.clone()).collect())
        }
        (Set(s), "isEmpty", []) => ConstBool(s.is_empty()),
        (Set(s), "addAll", [Set(t)]) => {
            s.extend(t.iter().cloned());
            ok
        }
        (Set(s), "clear", []) => {
            s.clear();
            ok
        }
        (Entry(k, _), "key", []) => *k.clone(),
        (Entry(_, v), "value", []) => *v.clone(),
        _ => bail!("invalid collection operation {method}"),
    })
}
