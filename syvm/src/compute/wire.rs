//! One request per TCP connection. Control frames contain bounded JSON. Buffer
//! sections immediately follow their descriptor and use little-endian float bits.
use super::*;
use serde::de::DeserializeOwned;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};

const MAGIC: &[u8; 4] = b"SYC1";
const HEADER_LIMIT: usize = 4096;
const CHUNK: usize = 16 * 1024;
const HEADER_BUDGET: Duration = Duration::from_secs(5);
const MAX_WORKER_BUDGET: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct Transfer {
    pub sent: u64,
    pub received: u64,
}

#[derive(Debug, PartialEq, Eq, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    seed: u64,
    owner: String,
    generation: u64,
    task_id: u64,
    attempt: u32,
    input_version: i64,
    state_version: i64,
    model_version: i64,
    code_version: String,
    operation: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Dtype {
    F32,
    F64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Shape {
    dtype: Dtype,
    rows: usize,
    cols: usize,
    bytes: usize,
}

impl Shape {
    fn of(b: &Buffer) -> Self {
        Self {
            dtype: if b.is_f32() { Dtype::F32 } else { Dtype::F64 },
            rows: b.rows,
            cols: b.cols,
            bytes: b.bytes(),
        }
    }

    fn validate(self) -> Result<(), ComputeError> {
        let width = match self.dtype {
            Dtype::F32 => 4,
            Dtype::F64 => 8,
        };
        let count = element_count(self.rows, self.cols, width)?;
        if count * width != self.bytes {
            return Err(ComputeError::ProtocolMismatch);
        }
        Ok(())
    }

    fn expected_result(self, op: &str, rhs: Self) -> Result<Self, ComputeError> {
        self.validate()?;
        rhs.validate()?;
        if self.dtype != rhs.dtype {
            return Err(ComputeError::Dtype);
        }
        match op {
            "vadd" | "samplePair" if self == rhs => Ok(self),
            "matvec" if self.cols == rhs.rows && rhs.cols == 1 => Ok(Self {
                cols: 1,
                bytes: self.bytes / self.cols,
                ..self
            }),
            "vadd" | "matvec" | "samplePair" => Err(ComputeError::Shape),
            _ => Err(ComputeError::ProtocolMismatch),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    id: Identity,
    budget_ms: u64,
    a: Shape,
    b: Shape,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    id: Identity,
    worker_id: String,
    pid: u32,
    output: Result<Shape, ComputeError>,
}

fn map_io(error: io::Error) -> ComputeError {
    match error.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => ComputeError::Deadline,
        _ => ComputeError::Disconnected,
    }
}

struct Channel<'a> {
    stream: TcpStream,
    end: Instant,
    totals: &'a mut Transfer,
}

impl Channel<'_> {
    fn write(&mut self, mut bytes: &[u8]) -> Result<(), ComputeError> {
        while !bytes.is_empty() {
            self.stream
                .set_write_timeout(Some(remaining(self.end)?))
                .map_err(map_io)?;
            let n = match self.stream.write(bytes) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                r => r.map_err(map_io)?,
            };
            if n == 0 {
                return Err(ComputeError::Disconnected);
            }
            self.totals.sent += n as u64;
            bytes = &bytes[n..];
        }
        Ok(())
    }

    fn read(&mut self, mut bytes: &mut [u8]) -> Result<(), ComputeError> {
        while !bytes.is_empty() {
            self.stream
                .set_read_timeout(Some(remaining(self.end)?))
                .map_err(map_io)?;
            let n = match self.stream.read(bytes) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                r => r.map_err(map_io)?,
            };
            if n == 0 {
                return Err(ComputeError::Disconnected);
            }
            self.totals.received += n as u64;
            bytes = &mut bytes[n..];
        }
        Ok(())
    }

    fn send_header(&mut self, header: &impl Serialize) -> Result<(), ComputeError> {
        let bytes = serde_json::to_vec(header).map_err(|_| ComputeError::ProtocolMismatch)?;
        if bytes.len() > HEADER_LIMIT {
            return Err(ComputeError::Full);
        }
        self.write(MAGIC)?;
        self.write(&(bytes.len() as u32).to_be_bytes())?;
        self.write(&bytes)
    }

    fn recv_header<T: DeserializeOwned>(&mut self) -> Result<T, ComputeError> {
        let mut magic = [0u8; 4];
        self.read(&mut magic)?;
        if &magic != MAGIC {
            return Err(ComputeError::ProtocolMismatch);
        }
        let mut size = [0u8; 4];
        self.read(&mut size)?;
        let n = u32::from_be_bytes(size) as usize;
        if n > HEADER_LIMIT {
            return Err(ComputeError::Full);
        }
        let mut bytes = vec![0; n];
        self.read(&mut bytes)?;
        serde_json::from_slice(&bytes).map_err(|_| ComputeError::ProtocolMismatch)
    }

    fn send_buffer(&mut self, buf: &Buffer) -> Result<(), ComputeError> {
        let mut scratch = Vec::with_capacity(CHUNK);
        match &buf.elements {
            Elements::F32(v) => {
                for chunk in v.chunks(CHUNK / 4) {
                    scratch.clear();
                    for x in chunk {
                        scratch.extend_from_slice(&x.to_le_bytes());
                    }
                    self.write(&scratch)?;
                }
            }
            Elements::F64(v) => {
                for chunk in v.chunks(CHUNK / 8) {
                    scratch.clear();
                    for x in chunk {
                        scratch.extend_from_slice(&x.to_le_bytes());
                    }
                    self.write(&scratch)?;
                }
            }
        }
        Ok(())
    }

    fn recv_buffer(&mut self, shape: Shape) -> Result<Buffer, ComputeError> {
        shape.validate()?;
        let mut data = vec![0; shape.bytes];
        self.read(&mut data)?;
        let elements = match shape.dtype {
            Dtype::F32 => Elements::F32(
                data.chunks_exact(4)
                    .map(|s| u32::from_le_bytes(s.try_into().unwrap()))
                    .collect(),
            ),
            Dtype::F64 => Elements::F64(
                data.chunks_exact(8)
                    .map(|s| u64::from_le_bytes(s.try_into().unwrap()))
                    .collect(),
            ),
        };
        Ok(Buffer {
            rows: shape.rows,
            cols: shape.cols,
            elements,
        })
    }
}

pub(super) fn remote(
    req: &TaskRequest,
    endpoint: &str,
    attempt: u32,
    end: Instant,
    totals: &mut Transfer,
) -> Result<Execution, ComputeError> {
    let addr: SocketAddr = endpoint
        .parse()
        .map_err(|_| ComputeError::ProtocolMismatch)?;
    let stream = TcpStream::connect_timeout(&addr, remaining(end)?).map_err(map_io)?;
    stream.set_nodelay(true).map_err(map_io)?;
    let mut channel = Channel {
        stream,
        end,
        totals,
    };
    let budget_ms = remaining(end)?.as_millis().max(1) as u64;
    let id = Identity {
        seed: req.seed,
        owner: req.owner.clone(),
        generation: req.generation,
        task_id: req.task_id,
        attempt,
        input_version: req.input_version,
        state_version: req.state_version,
        model_version: req.model_version,
        code_version: req.code_version.clone(),
        operation: req.operation.clone(),
    };
    let header = Request {
        id,
        budget_ms,
        a: Shape::of(&req.a),
        b: Shape::of(&req.b),
    };
    let expected = header.a.expected_result(&req.operation, header.b)?;
    channel.send_header(&header)?;
    // Check compatibility before sending potentially large buffers.
    let ready: Reply = channel.recv_header()?;
    if ready.id != header.id {
        return Err(ComputeError::ProtocolMismatch);
    }
    if ready.output? != expected {
        return Err(ComputeError::ProtocolMismatch);
    }
    channel.send_buffer(&req.a)?;
    channel.send_buffer(&req.b)?;
    let reply: Reply = channel.recv_header()?;
    if reply.id != header.id || ready.worker_id != reply.worker_id || ready.pid != reply.pid {
        return Err(ComputeError::ProtocolMismatch);
    }
    if reply.output? != expected {
        return Err(ComputeError::ProtocolMismatch);
    }
    let output = channel.recv_buffer(expected)?;
    remaining(end)?;
    Ok(Execution {
        output,
        worker_id: reply.worker_id,
        pid: reply.pid,
        attempt,
        sent_bytes: channel.totals.sent,
        received_bytes: channel.totals.received,
    })
}

fn connection(
    stream: TcpStream,
    worker_id: &str,
    code_version: &str,
    model_version: i64,
) -> Result<(), ComputeError> {
    stream.set_nodelay(true).map_err(map_io)?;
    let mut totals = Transfer::default();
    let mut channel = Channel {
        stream,
        end: Instant::now() + HEADER_BUDGET,
        totals: &mut totals,
    };
    let header: Request = channel.recv_header()?;
    let result = if header.id.code_version != code_version
        || header.id.model_version != model_version
        || header.id.attempt == 0
        || header.id.owner.is_empty()
    {
        Err(ComputeError::ProtocolMismatch)
    } else if header.budget_ms == 0 {
        Err(ComputeError::Deadline)
    } else {
        header.a.expected_result(&header.id.operation, header.b)
    };
    let mut reply = Reply {
        id: header.id,
        worker_id: worker_id.to_string(),
        pid: std::process::id(),
        output: result,
    };
    channel.send_header(&reply)?;
    reply.output.as_ref().map_err(Clone::clone)?;
    channel.end = Instant::now() + MAX_WORKER_BUDGET.min(Duration::from_millis(header.budget_ms));
    let a = channel.recv_buffer(header.a)?;
    let b = channel.recv_buffer(header.b)?;
    let result = run_native(&reply.id.operation, &a, &b, reply.id.seed);
    reply.output = result.as_ref().map(Shape::of).map_err(Clone::clone);
    eprintln!(
        "worker={} pid={} owner={} generation={} task={} attempt={} op={} bytes_in={} result_bytes={}",
        worker_id,
        reply.pid,
        reply.id.owner,
        reply.id.generation,
        reply.id.task_id,
        reply.id.attempt,
        reply.id.operation,
        channel.totals.received,
        result.as_ref().map_or(0,Buffer::bytes)
    );
    channel.send_header(&reply)?;
    channel.send_buffer(&result?)?;
    Ok(())
}

/// Each worker executes one bounded request at a time; parallelism is explicit
/// in the number of worker processes and controller compute pool threads.
pub fn serve(
    addr: &str,
    worker_id: &str,
    code_version: &str,
    model_version: i64,
) -> io::Result<()> {
    if worker_id.is_empty() || worker_id.len() > 128 || code_version != CODE_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid worker ID or incompatible CPU registry version",
        ));
    }
    let listener = TcpListener::bind(addr)?;
    println!(
        "worker_ready id={} pid={} address={} code={} model={}",
        worker_id,
        std::process::id(),
        listener.local_addr()?,
        code_version,
        model_version
    );
    io::stdout().flush()?;
    for incoming in listener.incoming() {
        let stream = match incoming {
            Ok(stream) => stream,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if let Err(error) = connection(stream, worker_id, code_version, model_version) {
            eprintln!("worker={} outcome={}", worker_id, error.kind());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> TaskRequest {
        TaskRequest {
            owner: "agent-7".into(),
            seed: 0,
            generation: 3,
            task_id: 17,
            input_version: 9,
            state_version: 11,
            model_version: 5,
            code_version: CODE_VERSION.into(),
            budget_ms: 2000,
            operation: "matvec".into(),
            a: Buffer::f64(2, 3, vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0]).unwrap(),
            b: Buffer::f64(3, 1, vec![1.0, 0.0, -2.0]).unwrap(),
        }
    }

    fn listen() -> (TcpListener, String) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        (listener, address)
    }

    #[test]
    fn real_tcp_retries_disconnected_attempt_then_returns_correct_result_and_counters() {
        let (first, first_addr) = listen();
        let (second, second_addr) = listen();
        std::thread::scope(|s| {
            s.spawn(move || {
                // Accept and close deterministically at the request boundary.
                drop(first.accept().unwrap());
            });
            s.spawn(move || {
                connection(second.accept().unwrap().0, "cpu-b", CODE_VERSION, 5).unwrap()
            });
            let r = execute(&request(), &[first_addr, second_addr]).unwrap();
            assert_eq!(r.output, Buffer::f64(2, 1, vec![-5.0, -8.0]).unwrap());
            assert_eq!((r.worker_id.as_str(), r.attempt), ("cpu-b", 2));
            assert!(r.sent_bytes >= 72 && r.received_bytes >= 16);
        });
    }

    #[test]
    fn worker_rejects_model_before_receiving_input() {
        let (worker, addr) = listen();
        std::thread::scope(|s| {
            s.spawn(move || {
                assert_eq!(
                    connection(worker.accept().unwrap().0, "old", CODE_VERSION, 4),
                    Err(ComputeError::ProtocolMismatch)
                );
            });
            assert_eq!(
                execute(&request(), &[addr]).unwrap_err(),
                ComputeError::ProtocolMismatch
            );
        });
    }

    #[test]
    fn unknown_attempt_is_rejected_before_payload_transfer() {
        let (peer, addr) = listen();
        std::thread::scope(|s| {
            s.spawn(move || {
                let mut totals = Transfer::default();
                let mut c = Channel {
                    stream: peer.accept().unwrap().0,
                    end: Instant::now() + HEADER_BUDGET,
                    totals: &mut totals,
                };
                let Request { mut id, a, b, .. } = c.recv_header().unwrap();
                id.attempt += 1;
                let output = a.expected_result(&id.operation, b);
                c.send_header(&Reply {
                    id,
                    worker_id: "cpu-c".into(),
                    pid: 1,
                    output,
                })
                .unwrap();
            });
            assert_eq!(
                execute(&request(), &[addr]).unwrap_err(),
                ComputeError::ProtocolMismatch
            );
        });
    }

    #[test]
    fn budget_zero_fails_before_dispatch() {
        let mut req = request();
        req.budget_ms = 0;
        assert_eq!(execute(&req, &[]).unwrap_err(), ComputeError::Deadline);
        assert_eq!(
            execute(&req, &["unused".into()]).unwrap_err(),
            ComputeError::Deadline
        );
    }
}
