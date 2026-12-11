# Stateful computation in Synotra

## Actors and typed requests

The compiler builds a nominal protocol for each actor from its unary handlers taking declared message types. `ActorRef<Counter>` carries the protocol of `Counter`. Names distinguish records with identical fields. Two handlers for the same request type on one actor are a compilation error. Constructor arguments, message fields and handler return types are checked. Across actors use `ref.send(msg)`, `ref.ask(msg)` or `ref.askAsync(msg, budgetMs)`. A named actor method is callable directly only inside its lexical scope.

```synotra
data message Add(val by: Int)
actor Counter() {
    var count: Int = 0
    io fun add(msg: Add): Int {
        count = count + msg.by
        return count
    }
}
actor main() {
    io fun run() {
        val counter = spawn(Counter)
        val pending = counter.askAsync(Add(2), 1000)
        val reply = awaitResult(pending)
        if (isOk(reply)) { println(unwrap(reply)) } else { println(errorOf(reply)) }
    }
}
```

A constructor initializes the private fields once. Each handler runs with its own frame stack and a working copy of the fields. The VM commits fields on normal return. Sending means the controller admitted the message. An ask completes when its handler returns or the request fails. Disk durability begins after the checkpoint file commit. An ask timeout can occur after the callee changed its state.

Mailboxes are FIFO in controller acceptance order. A sender's instructions execute in sequence. Interleaving between senders depends on scheduling. The controller dispatches at most one active handler per actor to a fixed actor pool. Each slice has an instruction budget, including nested calls and loop back edges. Await parks the active stack. A reply resolves a controller registration and can wake the suspended stack while ordinary messages are queued. A synchronous ask uses the same suspension path with a 30-second budget. A direct synchronous self-wait is diagnosed. A parked cycle terminates through a deadline. An accepted async request to self remains queued after its caller observes `SelfWait`.

`await(f)` returns a typed value or fails the handler. `awaitResult(f)` returns `Result<T,String>`. `cancelAsk(f)` reports whether cancellation won. Future handles belong to the creating handler. Returning from the handler releases outstanding registrations. Cancellation affects delivery of the reply. Already admitted messages and effects can still execute.

## CPU tasks and ownership

```synotra
val weights = buffer64(2, 2, 1, 2, 3, 4)
val readings = buffer64(2, 1, 5, 2)
val id = task("matvec", weights, readings, inputVersion, stateVersion, modelVersion, 5000, "configured")
```

A task captures two immutable buffers and scalar metadata. The controller reserves capacity for the inputs and a result, assigns a task ID and stamps the logical owner and generation. Submission returns immediately. When the current handler returns, the same actor may accept more inputs. The CPU pool calls the statically linked registry in `syvm/src/compute.rs`. `vadd` adds equal shapes, `matvec` multiplies an M×N matrix by an N×1 column, and `samplePair` chooses one of two equal-shaped inputs at each position. Pass the explicit integer seed as the ninth task argument for `samplePair`. Local execution and TCP execution call the same implementation. A new host function must supply its shape/size rules in the transport as well as its implementation and a new registry version.

Buffers retain f32 or f64 bit patterns in contiguous immutable storage shared by reference in one process. `buffer32` and `buffer64` take rows, columns and row-major elements. `getNumber(buf,row,col)` checks both indices and returns Float64. Inputs must have matching element types and nonzero checked dimensions. Each buffer is limited to 8 MiB. The registered Rust code is trusted for purity, memory use and thread safety. The VM catches native panics at the compute boundary. Pure Synotra functions cannot send messages, read actor fields, start tasks or invoke I/O functions. Workers receive functions by registry ID and immutable data. The API currently supports these registered kernels.

The owner's unary `TaskResult` handler receives `id`, `generation`, `inputVersion`, `stateVersion`, `modelVersion`, `value` and `error`. An empty error denotes a usable buffer. An error carries its category and a placeholder buffer which the application should ignore. Compare `ownerGeneration()` and the relevant dependency versions before committing a result. Applications choose whether to discard, recompute or re-evaluate it. `cancelTask(id)` returns true when the owning actor invalidates a pending result. The controller issues one terminal callback for an accepted task on a live owner, including cancellation. Publication of a terminal callback closes cancellation. Returning from that callback commits the actor's changes. A native computation may finish later. Its outstanding slot and input buffers survive until the computation returns.

Use typed arrays such as `array(1, 2, 3)` with checked indexing. Records are immutable. Lists, maps and sets passed in messages have value semantics. Option uses `some`, `none`, `isSome` and `unwrap`. Result uses `ok`, `err`, `isOk`, `unwrap` and `errorOf`. A projection of the wrong variant fails the handler. Provide a complete type where an empty value has no inferable element type, for example `var pending: Option<Int> = none()`.

## Scheduling, time and limits

| Mode | Input and time behavior |
| --- | --- |
| Default parallel | A finite input file supplies simulation timestamps in ascending order. The VM drains a batch of equal-time messages before advancing to the next timestamp. Wall time is Unix milliseconds. Monotonic time measures elapsed controller time. |
| `--paced-inputs` | Feed a finite input sequence against monotonic elapsed time relative to the restored simulation clock. Later observations enter mailboxes while earlier work is still running. A slow controller can miss real deadlines. |
| `--deterministic` or `--record FILE` | One actor worker, FIFO ready order, equal-time input file order, due timers before same-time inputs, timer ties by creation sequence. Incorporate computed results in increasing task ID order when actor work drains. Simulation time drives both observable clocks, including deadlines for suspended asks. |
| `--through T` | After the last batch, advance the simulation through inclusive time T. Earlier timers run at their own tick. The end-of-input cut retains future timers. |

Use `wallMillis()` for calendar time, `monoMillis()` for elapsed budgets, `simTime()` for world time, and `afterSim(ref,msg,ms)` or `afterReal(ref,msg,ms)` to schedule messages. Express application deadline policy in the handler by reading `awaitResult` or the task error, then skipping the update, using a fallback, or starting fresh work. Stop and delay decisions affect the world if an external simulation continues in real time.

`--seed` initializes actor-local pseudo-random streams. The actor ID allocation sequence assigns each stream. `randomInt()` advances the owner's state and `randomNext(seed)` is a pure step. Seeded task kernels use only their explicit input seed, including on retry. Snapshots preserve the allocator, initial seed and each existing stream.

Use `--workers`, `--compute-workers`, `--quantum`, `--max-actors`, `--mailbox`, `--mailbox-bytes`, `--max-pending`, `--max-bytes` and `--max-events` to set limits. `--help` shows defaults. Payload sizes are logical byte charges, including conservative per-value overhead. The controller bounds queued payloads, retained fields, parked frames, task inputs/results, pending requests, timers and monitor registrations. Active slices also have a per-turn limit. Outputs, journaled outcomes and diagnostic events have separate budgets. These are application-level limits; process RSS includes code, stacks, allocator and transfer scratch space. Submission uses immediate admission, so there is no queue of blocked senders. `trySend(ref,msg)` returns false on capacity exhaustion. Other delivery failures are explicit. Replies bypass normal mailbox capacity, and stop notifications and task results use bounded control slots.

A failed handler stops that actor and discards its working field updates. Its already issued messages and output requests remain effects. `watch(ref)` delivers `ActorStopped(actor,reason)` to a registered owner and `isStopped(ref)` queries current state. Pending asks observe `HandlerFailed` or `DestinationStopped`. Stop invalidates pending task updates. An application may spawn a fresh logical instance, or an operator may restore the entire controller checkpoint. Failures include `Full`, `DeadlineExceeded`, `Cancelled`, `Shape`, `Dtype`, `Disconnected`, and `ProtocolMismatch`. Disconnection and deadline do not establish whether computation took place.

## Storage and replay

Example commands are in the [README](../README.md#run-the-stateful-sample). The replaceable input boundary is a size-limited JSON array of `{at,target,message}` records. Each message uses the VM's tagged value representation. See [first.json](../example/stateful/first.json). The controller validates input shapes, types, references and routing. User inputs cannot supply runtime terminal notifications.

The controller owns the only ingress path. After the input source closes and the specified horizon finishes, it drains runnable work, outstanding tasks including invalidated native work, results and asks. No thread stack, pending continuation or ordinary queued envelope survives this cut. Timers hold the legitimate future messages that remain. An active handler that cannot reach this cut causes a failure at `--timeout-ms`. This limit covers reaching the safe point; filesystem flush time depends on the operating system.

`--checkpoint FILE` writes one globally consistent image of the actors, fields and numeric state, logical references, watches, stop status, timers, RNG streams, logical clocks and ID counters. Real timers store the remaining delay, so time offline is excluded. Files carry a format number, backend/version, model version, SHA-256 of the exact input IR and a payload checksum. Writing uses a same-directory temporary, file sync, atomic rename and directory sync. The file limit is 128 MiB. Unsupported handles cause an error. Restore checks the format, checksum, code/model pairing, actor IDs, field types and timer routes, creates a new generation, and resumes from saved logical references. The original run entry never runs on restore.

`--trace FILE --state-fields version,total --state-every 1` records diagnostic events. The envelope carries the run ID. Events carry identity, parent, owner, generation, simulation time, outcome and applicable task/dependency IDs. Sampling selects named fields at handler returns whose event ID is divisible by the frequency. Causal edges describe routing and execution. They do not establish subjective experience or the meaning of memory.

`--record FILE` runs an ordered experiment and stores its initial cut, seed, configuration, external inputs, event order, task signatures, local or remote outcomes, outputs, final state digest and completion marker. `--replay FILE` reruns actor bytecode with those inputs and outcomes. It never connects to a worker or sends recorded output to the application sink. Missing or extra outcomes, different task inputs, changed state/output/order, incompatible code and incomplete files fail comparison. Normal parallel traces are diagnostic; a reproducible experiment needs its complete journal. Reproduction is scoped to a matching execution environment and CPU backend. Real-world output adapters beyond the CLI output sink are future work.

## Distributed execution

Start a worker on each compute host, for example `syvm --listen 0.0.0.0:9101 --worker-id left --model-version 1`. On the controller, pass a comma-separated list of reachable numeric IP:port endpoints with `--remote`. Host IDs are diagnostic labels. Each worker reports its OS PID and actual listen address at startup, and logs each computed task and attempt. The transport is plain TCP for use between trusted hosts.

| Placement argument | Behavior |
| --- | --- |
| `"local"` | Run in the bounded local compute pool. |
| `"configured"` | Use the configured worker list when present, otherwise the local pool. |
| `"remote"` | Require a worker list. The task ID rotates the preferred endpoint. |
| `"remote:0"`, `"remote:1"` | Select the first or second configured worker as the initial destination. |

Each worker processes one request at a time. A connection carries one request. The versioned control header (`SYC1`, capped at 4096 bytes) declares function ID, code/model versions, owner, generation, task and attempt IDs, dependency versions, time budget, seed and input descriptors. The worker validates the header and acknowledges the expected result shape before reading separate little-endian binary payload sections. The controller checks the identity on both replies. The controller's monotonic deadline is authoritative. Workers receive a relative budget and perform their own elapsed-time checks.

Only pure work is retried, on connection loss, following at most three configured endpoints. A completed calculation whose reply was lost can execute a second time. The controller accepts one terminal outcome against its pending task table. `--metrics FILE` reports actual control and payload bytes on controller sockets, including interrupted attempts. Replay exposes the original transfer separately. The operator decides placement using actual transfer size, grain of work and available CPUs. Controller recovery requires an explicit checkpoint restore.

## Compatibility and evidence

Recompile existing `.sy` examples with both binaries from the same checkout. Handler parameters that identify the same request must be given distinct request types. A typed field initializer runs once. Declare any mutable empty generic with its element type. Top-level zero-argument `io fun main()` also provides an entry point. The original examples include intentionally invalid source; their baseline results are recorded in the [acceptance record](ai-dev/verification.md).

The tests exercise real worker processes on loopback, delayed and duplicate replies, and loss of a reply after the worker computed it. The [benchmark](../scripts/actor_bench.py) reports Linux /proc measurements; a timing from one machine is a measurement of that configuration.
