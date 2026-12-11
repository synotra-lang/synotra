# Stateful runtime acceptance record

Baseline was `e26f814df911cf97a5a937d02a938330ed42dbc5` on a clean `main`. The baseline build initially lacked a C linker in PATH. With the installed x86_64 GCC wrapper, `cargo build --workspace` succeeded and `cargo test --workspace` passed three compiler diagnostics tests. There were zero VM tests. Of the 23 original examples, 09–15 and `type_mismatch.sy` failed compilation at baseline. The remaining 15 returned success from both commands. Seven top-level entry examples formerly returned success from the VM after printing a missing-entry diagnostic. The new compiler emits an entry actor for a zero-argument top-level `io fun main()`; the original examples retain their respective success/failure exit statuses.

## Acceptance tests

Run the four commands in the README's Verify section for compiler, runtime and process checks, followed by the benchmark. Each Python test builds its fixture from actual Synotra source. The Rust suites include low-level buffer, transport and interrupted-write checks. Debug and release compiler/VM builds and both process suites were exercised on Linux.

| Requirement | Checks | Observed result |
| --- | --- | --- |
| Typed mailbox protocol and effect isolation | `synotra/tests/protocol.rs`, system protocol errors, lifecycle lexical-scope case | Refused unknown request, ambiguous handlers, bad return or assignment, mutable sharing, reserved completion construction and pure I/O. Nominally distinct equal-shaped requests can coexist. |
| Scheduling, bounded queues and non-reentrant waits | Single worker FIFO/async test, long-loop progress, concurrent senders, cyclic/self waits, payload and retained-ask limits | Other actors progressed during a wait and during a long loop. A full mailbox rejected admission. Two competing senders updated the same state serially. |
| Numeric values and ownership | CPU and wire unit tests, tagged-value, shape and seed tests | F32/F64 buffers retain their bits and lifetime. Matrix-vector and vector results came from actual CPU work. A shape error preserved the owner's state. Explicit task seeds yielded the same choices locally and over TCP. |
| Cancellation, stop and late delivery | Lifecycle cancel/complete, monitor, timer cleanup and generation cases | Completion and cancellation each won in controlled scenarios. Stopped targets resolved waiters and notified monitors. A previous-generation reply failed validation. |
| Time and input | Recurring simulation timers, remaining real timer across two cuts, paced input rendezvous | Ticks fired at their due time. Recording preserved clock and random state. A later timestamp reached the owner while the first remote calculation's reply was held. |
| Snapshot and replay | Checkpoint/versions, incomplete journals, invalid fields/IDs/timer routes, storage pre-rename fault, infinite handler deadline | Continuous and restored runs had equal serialized logical state and equal application output. The earlier file survived a failed write. Restore issued a fresh generation. Offline replay produced no application stdout. |
| Multiple workers and retries | Two independent binaries, worker/model mismatch, dropped and duplicated replies | Two PIDs processed one owner's work. A response gate killed a worker after it computed the answer and withheld its reply. A second worker recomputed the job and the actor adopted one result. |
| Load measurements | `scripts/actor_bench.py` | Recorded below. |

One loopback run used worker `left` PID 289580 and `right` PID 289581. In generation 5700359365211696178, `main` sent task 2 (`matvec`) to right and task 3 (`vadd`) to left. Recording four tasks transferred 3772 bytes on the controller sockets. After left exited, right completed task 9 on attempt 2 in the restored generation. The application reported `after version=3 adopted=4 total=28`. With both workers offline, replay compared nine output chunks, emitted zero application output bytes and transferred zero TCP bytes.

## Actor measurement

Command: `python3 scripts/actor_bench.py --bin-dir target/release --actors 5000 --workers 2`. Single run on NixOS Linux 6.18.66, x86_64 Intel Core i9-9900K at 3.60 GHz, 16 logical CPUs, rustc 1.100.1, release profile. The workload creates 5000 counters plus the main actor, sends one message per counter, and drains. Each observation below belongs to this run.

| Actors | Actor workers | Sampled peak OS threads | Peak RSS | Process elapsed | VM elapsed | Dispatches | Cumulative ready wait | Maximum ready wait | TCP bytes |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 5001 | 2 | 5 | 13840 KiB | 104003 µs | 100470 µs | 20003 | 24763364 ns | 9 µs | 0 |

Thread count and RSS were sampled from Linux /proc 90 times. VM ready wait is the delay between enqueueing a runnable actor and dispatching its next slice. The benchmark uses local messages. The separate TCP sample measures transport bytes. Timings vary between runs.

## Verification boundary

The process tests use two independent workers on the same physical machine. Two-host networking, other CPU architectures, power removal during directory sync, and long-duration production workloads were not exercised. The persistence fault test injects failure after syncing a temporary and before replacing the prior file. Reproducibility applies to the supported ordered mode with a complete journal and compatible execution environment.
