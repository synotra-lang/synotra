//! Trusted pure CPU operations. Only immutable buffers cross this boundary.
mod wire;

use serde::{Deserialize, Serialize};
use std::hash::Hash;
use std::panic::catch_unwind;
use std::sync::Arc;
use std::time::{Duration, Instant};
pub use wire::serve;

pub const CODE_VERSION: &str = "cpu-v1";
pub const MAX_BUFFER_BYTES: usize = 8 * 1024 * 1024;
const MAX_ATTEMPTS: usize = 3;

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error, Serialize, Deserialize)]
pub enum ComputeError {
    #[error("shape or index mismatch")]
    Shape,
    #[error("numeric element types differ")]
    Dtype,
    #[error("buffer or frame exceeds configured limit")]
    Full,
    #[error("unsupported protocol, operation, model, or code version")]
    ProtocolMismatch,
    #[error("worker disconnected")]
    Disconnected,
    #[error("deadline exceeded")]
    Deadline,
    #[error("native operation failed")]
    NativeFailure,
}

impl ComputeError {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Shape => "Shape",
            Self::Dtype => "Dtype",
            Self::Full => "Full",
            Self::ProtocolMismatch => "ProtocolMismatch",
            Self::Disconnected => "Disconnected",
            Self::Deadline => "Deadline",
            Self::NativeFailure => "NativeFailure",
        }
    }
}

// Integers preserve signed zero, NaN payloads and float width in checkpoints.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
enum Elements {
    F32(Arc<[u32]>),
    F64(Arc<[u64]>),
}

#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(try_from = "BufferRepr")]
pub struct Buffer {
    rows: usize,
    cols: usize,
    elements: Elements,
}

#[derive(Deserialize)]
struct BufferRepr {
    rows: usize,
    cols: usize,
    elements: Elements,
}

fn element_count(rows: usize, cols: usize, width: usize) -> Result<usize, ComputeError> {
    if rows == 0 || cols == 0 {
        return Err(ComputeError::Shape);
    }
    rows.checked_mul(cols)
        .filter(|&n| n <= MAX_BUFFER_BYTES / width)
        .ok_or(ComputeError::Full)
}

impl TryFrom<BufferRepr> for Buffer {
    type Error = ComputeError;
    fn try_from(b: BufferRepr) -> Result<Self, Self::Error> {
        let (len, width) = match &b.elements {
            Elements::F32(data) => (data.len(), 4),
            Elements::F64(data) => (data.len(), 8),
        };
        if element_count(b.rows, b.cols, width)? != len {
            return Err(ComputeError::Shape);
        }
        Ok(Self {
            rows: b.rows,
            cols: b.cols,
            elements: b.elements,
        })
    }
}

impl Buffer {
    pub fn f32(rows: usize, cols: usize, values: Vec<f32>) -> Result<Self, ComputeError> {
        if element_count(rows, cols, 4)? != values.len() {
            return Err(ComputeError::Shape);
        }
        Ok(Self {
            rows,
            cols,
            elements: Elements::F32(values.into_iter().map(f32::to_bits).collect()),
        })
    }

    pub fn f64(rows: usize, cols: usize, values: Vec<f64>) -> Result<Self, ComputeError> {
        if element_count(rows, cols, 8)? != values.len() {
            return Err(ComputeError::Shape);
        }
        Ok(Self {
            rows,
            cols,
            elements: Elements::F64(values.into_iter().map(f64::to_bits).collect()),
        })
    }

    pub fn rows(&self) -> usize {
        self.rows
    }
    pub fn cols(&self) -> usize {
        self.cols
    }
    pub fn is_f32(&self) -> bool {
        matches!(&self.elements, Elements::F32(_))
    }
    pub fn bytes(&self) -> usize {
        match &self.elements {
            Elements::F32(v) => v.len() * 4,
            Elements::F64(v) => v.len() * 8,
        }
    }

    pub fn get(&self, row: usize, col: usize) -> Result<f64, ComputeError> {
        if row >= self.rows || col >= self.cols {
            return Err(ComputeError::Shape);
        }
        let i = row * self.cols + col;
        Ok(match &self.elements {
            Elements::F32(v) => f32::from_bits(v[i]) as f64,
            Elements::F64(v) => f64::from_bits(v[i]),
        })
    }
}

pub struct TaskRequest {
    pub owner: String,
    pub generation: u64,
    pub task_id: u64,
    pub input_version: i64,
    pub state_version: i64,
    pub model_version: i64,
    pub operation: String,
    pub a: Buffer,
    pub b: Buffer,
    pub budget_ms: u64,
    pub seed: u64,
    pub code_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Execution {
    pub output: Buffer,
    pub worker_id: String,
    pub pid: u32,
    pub attempt: u32,
    pub sent_bytes: u64,
    pub received_bytes: u64,
}

type NativeFunction = fn(&Buffer, &Buffer, u64) -> Result<Buffer, ComputeError>;

// A statically linked host extends this table and bumps CODE_VERSION. No runtime
// symbol lookup or arbitrary user code executes on a compute worker.
const REGISTRY: &[(&str, NativeFunction)] = &[
    ("vadd", vadd),
    ("matvec", matvec),
    ("samplePair", sample_pair),
];

fn run_native(name: &str, a: &Buffer, b: &Buffer, seed: u64) -> Result<Buffer, ComputeError> {
    let (_, f) = REGISTRY
        .iter()
        .find(|(id, _)| *id == name)
        .ok_or(ComputeError::ProtocolMismatch)?;
    if a.is_f32() != b.is_f32() {
        return Err(ComputeError::Dtype);
    }
    catch_unwind(|| f(a, b, seed)).map_err(|_| ComputeError::NativeFailure)?
}

/// Independently choose from two input arrays using an explicit task-local stream.
fn sample_pair(a: &Buffer, b: &Buffer, mut seed: u64) -> Result<Buffer, ComputeError> {
    if a.rows != b.rows || a.cols != b.cols {
        return Err(ComputeError::Shape);
    }
    let mut pick_left = || {
        seed = crate::actor::next_random(seed);
        seed >> 63 == 0
    };
    let elements = match (&a.elements, &b.elements) {
        (Elements::F32(x), Elements::F32(y)) => Elements::F32(
            x.iter()
                .zip(y.iter())
                .map(|(&x, &y)| if pick_left() { x } else { y })
                .collect(),
        ),
        (Elements::F64(x), Elements::F64(y)) => Elements::F64(
            x.iter()
                .zip(y.iter())
                .map(|(&x, &y)| if pick_left() { x } else { y })
                .collect(),
        ),
        _ => return Err(ComputeError::Dtype),
    };
    Ok(Buffer {
        rows: a.rows,
        cols: a.cols,
        elements,
    })
}

fn vadd(a: &Buffer, b: &Buffer, _: u64) -> Result<Buffer, ComputeError> {
    if (a.rows, a.cols) != (b.rows, b.cols) {
        return Err(ComputeError::Shape);
    }
    let elements = match (&a.elements, &b.elements) {
        (Elements::F32(x), Elements::F32(y)) => Elements::F32(
            x.iter()
                .zip(y.iter())
                .map(|(&i, &j)| (f32::from_bits(i) + f32::from_bits(j)).to_bits())
                .collect(),
        ),
        (Elements::F64(x), Elements::F64(y)) => Elements::F64(
            x.iter()
                .zip(y.iter())
                .map(|(&i, &j)| (f64::from_bits(i) + f64::from_bits(j)).to_bits())
                .collect(),
        ),
        _ => return Err(ComputeError::Dtype),
    };
    Ok(Buffer {
        rows: a.rows,
        cols: a.cols,
        elements,
    })
}

fn matvec(a: &Buffer, b: &Buffer, _: u64) -> Result<Buffer, ComputeError> {
    if a.cols != b.rows || b.cols != 1 {
        return Err(ComputeError::Shape);
    }
    let elements = match (&a.elements, &b.elements) {
        (Elements::F32(x), Elements::F32(y)) => Elements::F32(
            x.chunks_exact(a.cols)
                .map(|row| {
                    row.iter()
                        .zip(y.iter())
                        .map(|(&i, &j)| f32::from_bits(i) * f32::from_bits(j))
                        .sum::<f32>()
                        .to_bits()
                })
                .collect(),
        ),
        (Elements::F64(x), Elements::F64(y)) => Elements::F64(
            x.chunks_exact(a.cols)
                .map(|row| {
                    row.iter()
                        .zip(y.iter())
                        .map(|(&i, &j)| f64::from_bits(i) * f64::from_bits(j))
                        .sum::<f64>()
                        .to_bits()
                })
                .collect(),
        ),
        _ => return Err(ComputeError::Dtype),
    };
    Ok(Buffer {
        rows: a.rows,
        cols: 1,
        elements,
    })
}

fn remaining(end: Instant) -> Result<Duration, ComputeError> {
    end.checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or(ComputeError::Deadline)
}

/// Called exclusively on the bounded compute pool. The caller accounts for time
/// waiting in that pool and checks its authoritative deadline again on receipt.
#[cfg(test)]
pub fn execute(req: &TaskRequest, endpoints: &[String]) -> Result<Execution, ComputeError> {
    execute_counted(req, endpoints, &mut 0)
}

pub fn execute_counted(
    req: &TaskRequest,
    endpoints: &[String],
    bytes: &mut u64,
) -> Result<Execution, ComputeError> {
    if req.code_version != CODE_VERSION || !REGISTRY.iter().any(|(name, _)| *name == req.operation)
    {
        return Err(ComputeError::ProtocolMismatch);
    }
    let end = Instant::now()
        .checked_add(Duration::from_millis(req.budget_ms))
        .ok_or(ComputeError::Deadline)?;
    remaining(end)?;
    if endpoints.is_empty() {
        let output = run_native(&req.operation, &req.a, &req.b, req.seed)?;
        remaining(end)?;
        return Ok(Execution {
            output,
            worker_id: "local".to_string(),
            pid: std::process::id(),
            attempt: 1,
            sent_bytes: 0,
            received_bytes: 0,
        });
    }
    let mut totals = wire::Transfer::default();
    for (i, endpoint) in endpoints.iter().take(MAX_ATTEMPTS).enumerate() {
        let attempt = (i + 1) as u32;
        let outcome = wire::remote(req, endpoint, attempt, end, &mut totals);
        *bytes = totals.sent.saturating_add(totals.received);
        match outcome {
            Err(ComputeError::Disconnected) => {
                eprintln!("task={} attempt={attempt} worker={endpoint} outcome=Disconnected sent_bytes={} received_bytes={}", req.task_id, totals.sent, totals.received);
            }
            result => return result,
        }
    }
    Err(ComputeError::Disconnected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_input_survives_original_owner_and_results_have_independent_storage() {
        let original = Buffer::f32(1, 2, vec![1.5, -3.0]).unwrap();
        let input = original.clone();
        match (&original.elements, &input.elements) {
            (Elements::F32(a), Elements::F32(b)) => assert!(Arc::ptr_eq(a, b)),
            _ => unreachable!(),
        }
        drop(original);
        let output = run_native("vadd", &input, &input, 0).unwrap();
        assert_eq!(output.get(0, 0), Ok(3.0));
        assert_eq!(output.get(0, 1), Ok(-6.0));
        assert_eq!(input.get(0, 1), Ok(-3.0));
        assert_eq!(output.get(1, 0), Err(ComputeError::Shape));
    }

    #[test]
    fn reject_bad_shape_width_and_nonmatching_element_count() {
        let v = Buffer::f32(2, 1, vec![2.0; 2]).unwrap();
        let w = Buffer::f64(1, 2, vec![1.0; 2]).unwrap();
        assert_eq!(run_native("matvec", &v, &w, 0), Err(ComputeError::Dtype));
        assert_eq!(run_native("matvec", &v, &v, 0), Err(ComputeError::Shape));
        assert_eq!(Buffer::f32(usize::MAX, 2, vec![]), Err(ComputeError::Full));
        assert_eq!(Buffer::f64(1, 2, vec![0.0]), Err(ComputeError::Shape));
        assert_eq!(Buffer::f32(0, 0, vec![]), Err(ComputeError::Shape));
        assert!(
            serde_json::from_str::<Buffer>(r#"{"rows":2,"cols":2,"elements":{"F64":[1]}}"#)
                .is_err()
        );
    }

    #[test]
    fn float_bits_survive_snapshot_including_nan_and_negative_zero() {
        let v = Buffer::f32(1, 2, vec![-0.0, f32::from_bits(0x7fc00001)]).unwrap();
        assert_eq!(
            serde_json::from_str::<Buffer>(&serde_json::to_string(&v).unwrap()).unwrap(),
            v
        );
    }
}
