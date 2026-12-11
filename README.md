# Synotra

Synotra compiles `.sy` programs to JSON intermediate representation (`.syi`). The Rust VM schedules actors on a configurable set of threads. An actor can send typed requests, suspend a handler while awaiting a reply, and submit immutable numeric inputs to local CPU threads or a separate TCP worker. Only the owning actor's handler can commit its fields.

The [stateful computation example](example/stateful/observations.sy) processes observations while earlier calculations are outstanding. It demonstrates checking dependencies, dropping stale results and checkpointing a drained controller. The [runtime guide](docs/stateful-runtime.md) covers input, scheduling, cancellation, files, replay and deployment.

## Quick Start

### Installation

```bash
# Clone the repository
git clone https://github.com/synotra-lang/synotra
cd synotra

# Build the compiler and VM (release mode for best performance)
cargo build --release
```


### Running Programs

Use the `run.sh` script for quick development:

```bash
# Run a .sy file directly
./run.sh example/01_hello_world.sy
```

## Language Syntax

### Hello World

```synotra
actor main(name: String) {
    io fun run() {
        println("Hello, World!")
    }
}
```

### Variables and String Interpolation

```synotra
actor main(name: String) {
    io fun run() {
        var greeting = "Hello"
        var target = "World"
        println("${greeting}, ${target}!")
        
        var x = 10
        var y = 20
        println("Sum: ${x + y}")
    }
}
```

### Control Flow

```synotra
actor main(name: String) {
    io fun run() {
        // If-else
        var x = 10
        if (x > 5) {
            println("x is greater than 5")
        } else {
            println("x is less than or equal to 5")
        }
        
        // While loop
        var counter = 0
        while (counter < 3) {
            println("Counter: ${counter}")
            counter = counter + 1
        }
        
        // For loop
        for (i in 0..5) {
            println("For loop: ${i}")
        }
    }
}
```

### Data Messages

```synotra
data message User(val id: Int, val name: String)
data message Task(val id: Int, val description: String, val assignee: User)

actor main(name: String) {
    io fun run() {
        // Create messages
        var user = User(1, "Alice")
        println("User: ${user.name} (ID: ${user.id})")
        
        // Nested messages
        var task = Task(101, "Review code", user)
        println("Task: ${task.description}")
        println("Assigned to: ${task.assignee.name}")
        
        // Direct nesting
        var task2 = Task(102, "Write docs", User(2, "Bob"))
        println("Task assigned to ${task2.assignee.name}")
    }
}
```

### Functions

```synotra
// Pure function with return value
fun add(a: Int, b: Int): Int {
    return a + b
}

// Pure function without return value (return type omitted)
fun log(msg: String) {
    // ...
}
```

```synotra
io fun printMessage(msg: String) {
    println(msg)
}
```

### Actor Spawning and Message Passing

```synotra
data message Task(val id: Int, val description: String)

// Worker actor processes tasks
actor Worker(workerId: Int) {
    io fun receive(task: Task) {
        println("Worker ${workerId} processing task ${task.id}: ${task.description}")
    }
}

// Main actor spawns workers and sends tasks
actor main(name: String) {
    io fun run() {
        // Spawn workers
        var worker1 = spawn(Worker, 1)
        var worker2 = spawn(Worker, 2)
        
        // Send messages (fire-and-forget)
        worker1.send(Task(101, "Process data batch 1"))
        worker2.send(Task(102, "Process data batch 2"))
        
        // Ask (synchronous request-response)
        worker1.ask(Task(103, "Urgent analysis"))
        
        println("All tasks dispatched!")
    }
}
```

## Language Features

### Data Types

- **Primitives**: `Bool`, `Int`, `Float32`, `Float64`, `String`
- **Numeric data**: homogeneous arrays and immutable rectangular CPU buffers
- **Tagged values**: `Option<T>`, `Result<T, String>` and checked accessors
- **Messages**: User-defined via `data message`
- **Actors**: `ActorRef<ActorType>`

### Control Flow

- **Conditionals**: `if`/`else`
- **Loops**: `while`, `for (i in start..end)`
- **Functions**: `fun` (pure), `io fun` (side effects)

### Operators

- **Arithmetic**: `+`, `-`, `*`, `/`
- **Comparison**: `==`, `!=`, `<`, `<=`, `>`, `>=`
- **String Interpolation**: `"Hello ${name}!"`

### Actor Features

- **Data Messages**: `data message Name(val field: Type, ...)`
- **Field Access**: `msg.fieldName`, `msg.nested.field`
- **Spawning**: `var actor = spawn(ActorType, args...)`
- **Send**: `actor.send(message)` - Fire-and-forget
- **Ask**: `var result = actor.ask(message)` - Request-response
- **IO Safety**: Compile-time checks for side-effecting code

## Examples

All examples are in the `example/` directory:

```bash
./run.sh example/01_hello_world.sy    # Hello World
./run.sh example/02_control_flow.sy   # If/else, loops
./run.sh example/03_variables.sy      # Variables and interpolation
./run.sh example/04_functions.sy      # Pure function definitions
./run.sh example/05_messages.sy       # Data messages and field access
./run.sh example/06_actors.sy         # Actor spawning and messaging
./run.sh example/07_advanced_actors.sy # Advanced actor communication (ActorRef)
```

## Project Structure

```
synotra/
├── synotra/           # Compiler
│   ├── src/
│   │   ├── lexer.rs      # Tokenizer (Logos)
│   │   ├── parser.rs     # Parser (Chumsky)
│   │   ├── ast.rs        # Abstract Syntax Tree
│   │   ├── sema.rs       # Semantic analyzer (type checking, IO safety)
│   │   ├── codegen.rs    # IR code generation
│   │   ├── ir.rs         # Intermediate representation
│   │   └── main.rs       # CLI entry point
│   └── Cargo.toml
├── syvm/              # Virtual Machine
│   ├── src/
│   │   ├── bytecode.rs   # IR data structures
│   │   ├── actor.rs      # Resumable VM frames and value operations
│   │   ├── runtime.rs    # Scheduler, mailboxes, timers and completion
│   │   ├── compute.rs    # CPU registry and worker transport
│   │   ├── storage.rs    # Checkpoint and journal files
│   │   └── main.rs       # CLI entry point
│   └── Cargo.toml
├── example/           # Example programs (.sy files)
├── run.sh            # Compile and run script
└── README.md
```

## Run the stateful sample

Build the compiler and VM with `cargo build --release`. All commands below run from the repository root.

```bash
target/release/synotra example/stateful/observations.sy
ir=example/stateful/observations.syi
target/release/syvm "$ir" --inputs example/stateful/first.json --record run.syj --checkpoint state.syc
target/release/syvm "$ir" --restore state.syc --inputs example/stateful/next.json --deterministic
target/release/syvm "$ir" --replay run.syj
target/release/syvm "$ir" --inputs example/stateful/faults.json --deterministic --mailbox 2
```

The first two observations arrive at simulation time 10. The two results for version 1 are stale. The actor accepts both results for version 2 and its total reaches 13. After restoring the checkpoint and processing version 3, it has accepted four results and its total is 28. Replay compares the recorded outputs using an in-memory sink.

Run these in separate terminals to distribute one actor's work. Use the workers' reachable IP addresses in the controller command for a LAN deployment. Each machine needs a compatible `syvm` binary with the same CPU registry and model version.

```bash
target/release/syvm --listen 127.0.0.1:9101 --worker-id left
target/release/syvm --listen 127.0.0.1:9102 --worker-id right
target/release/syvm example/stateful/observations.syi --inputs example/stateful/all.json \
  --remote 127.0.0.1:9101,127.0.0.1:9102 --trace workers.json
```

## Verify

```bash
cargo test --workspace
cargo build --workspace
python3 tests/system.py
python3 tests/lifecycle.py
python3 scripts/actor_bench.py --bin-dir target/debug --actors 5000 --workers 2
```

The process tests compile fresh Synotra source, exercise restore and replay, and inject worker failure on real TCP connections. The Linux benchmark samples OS threads and peak RSS, and reads actor count, scheduling delay and transfer bytes from the VM.

## Scope

The current controller hosts all stateful actors. The worker protocol accepts registered stateless CPU functions. Actor references are logical IDs within one controller. Recovery is explicit from a completed checkpoint. Reproducible experiments use ordered scheduling, a fixed seed and a recorded input sequence in a matching execution environment.

General remote actors, migration, automatic controller failover, CRDTs, GPUs, automatic differentiation and JIT/AOT are future work. Application code defines learning, memory and the meaning of an observation. This sample exercises the execution infrastructure.

## License

MIT License

## Contributing

Contributions welcome! Please open issues or pull requests.
