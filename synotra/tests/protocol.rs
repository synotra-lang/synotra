use std::fs;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

const ECHO: &str = r#"
data message Read(val key: Int)
data message Other(val key: Int)
actor Counter(start: Int) {
    var n: Int = start
    io fun read(msg: Read): Int {
        n = n + msg.key
        return n
    }
}
"#;

fn compile(source: &str) -> (Output, Option<serde_json::Value>) {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "synotra-compile.sy-path-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&dir).unwrap();
    let src = dir.join("test.sy");
    fs::write(&src, source).unwrap();
    let command = Command::new(env!("CARGO_BIN_EXE_synotra"))
        .arg(&src)
        .output()
        .unwrap();
    let artifact = fs::read(src.with_extension("syi"))
        .ok()
        .map(|data| serde_json::from_slice(&data).unwrap());
    fs::remove_dir_all(dir).unwrap();
    (command, artifact)
}

fn reject(source: &str, diagnostic: &str) {
    let (cmd, ir) = compile(source);
    let err = String::from_utf8(cmd.stderr).unwrap();
    assert!(
        !cmd.status.success() && ir.is_none(),
        "compiled invalid source {source}"
    );
    assert!(err.contains(diagnostic), "expected {diagnostic} in {err}");
}

#[test]
fn actor_ref_checks_the_request_and_its_declared_return_type() {
    for (body, error) in [
        ("c.ask(Other(0))", "does not accept request Other"),
        ("c.send(Other(0))", "does not accept request Other"),
        ("c.askAsync(Other(0), 5)", "does not accept request Other"),
        ("val s: String = c.ask(Read(1))", "Type mismatch"),
        (
            "var result: String result = await(c.askAsync(Read(1), 5))",
            "Type mismatch",
        ),
        ("c.read(Read(1))", "Unknown method"),
        ("c.send(Read(false))", "Type mismatch"),
        ("val x = c.n", "Cannot access field"),
    ] {
        reject(
            &format!("{ECHO} actor main() {{ io fun run() {{ val c=spawn(Counter,0) {body} }} }}"),
            error,
        );
    }
}

#[test]
fn declared_routes_are_unambiguous_and_all_return_paths_are_checked() {
    let with = |f: &str| format!("data message Read(val k:Int) actor A() {{ {f} }}");
    reject(
        &with("io fun one(r: Read) {} io fun two(r: Read): Int { return 1 }"),
        "Ambiguous handlers",
    );
    reject(
        &with("io fun one(r: Read): Bool { return 1 }"),
        "Type mismatch",
    );
    reject(
        &with("io fun one(r: Read): Int { if (r.k == 0) { return 0 } }"),
        "Missing return",
    );
    reject(&with("io fun one(r: Read) { return 1 }"), "Type mismatch");
    let (out, _) = compile(&with(
        "io fun one(r: Read): Int { if (r.k == 0) { return 0 } else { return 1 } }",
    ));
    assert!(out.status.success());
}

#[test]
fn checked_effects_and_immutable_handoffs() {
    for (source, message) in [
        ("actor A() { var n:Int=0 fun bypass():Int { return n } }", "Undefined variable"),
        ("actor A() {} fun escape():ActorRef<A> { return spawn(A) }", "spawn requires io"),
        ("io fun log():Int { println(1) return 1 } fun indirect():Int { return log() }", "requires io"),
        ("fun now():Int { return wallMillis() }", "requires io"),
        ("actor A() { io fun run() { var b=buffer64(1,1,1) b[0] = 2 } }", "does not support index assignment"),
        ("actor A() { io fun run() { var b=array(1,2) b[0] = 2 } }", "does not support index assignment"),
        ("data message Leak(val f:Option<Future<Int>>)", "Futures are local"),
        ("actor Fake() {io fun run() { val v=TaskResult() }}", "runtime event"),
        ("actor A(){io fun run() { val r=selfRef() val b=buffer32(1,1,1) task(\"vadd\",b,b,0,0,1,1,\"local\") }}", "needs a handler"),
    ] {
        reject(source,message);
    }
}

#[test]
fn typed_handlers_and_numeric_inputs_lower_through_the_normal_compiler() {
    let source = format!(
        "{ECHO} {}",
        r#"
        fun twice(x: Float64): Float64 { return x + x }
        actor main() {
            io fun run() {
                val c=spawn(Counter, 3)
                val f: Future<Int> = c.askAsync(Read(2), 1000)
                val result: Result<Int,String> = awaitResult(f)
                if (isOk(result)) { println(unwrap(result)) }
                val a: Array<Float64> = array(twice(0.5), -1.0)
                val b=buffer32(1,2, a[0], a[1])
                val option: Option<Float64> = some(getNumber(b,0,1))
                if (isSome(option)) { println(unwrap(option)) }
            }
        }
    "#
    );
    let (cmd, ir) = compile(&source);
    assert!(
        cmd.status.success(),
        "{}",
        String::from_utf8_lossy(&cmd.stderr)
    );
    let ir = ir.unwrap();
    assert_eq!(ir["messages"]["Read"][0], serde_json::json!(["key", "Int"]));
    assert!(ir["actors"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["name"] == "$functions"));
}

#[test]
fn inferred_bindings_cannot_keep_unknown_element_types() {
    for body in [
        "var xs = List.new() xs.add(1) val s:String = xs[0]",
        "var n=none() n=some(1) val s:String=unwrap(n)",
        "val xs=array(List.new()) val values=xs[0] val i:Int=values[0]",
    ] {
        reject(
            &format!("io fun main(){{{body}}}"),
            "explicit type annotation",
        );
    }
    let (cmd, _) =
        compile("io fun main(){var n:Option<Int> = none() n=some(1) println(unwrap(n))}");
    assert!(
        cmd.status.success(),
        "{}",
        String::from_utf8_lossy(&cmd.stderr)
    );
}

#[test]
fn function_entry_and_collection_iteration_lower_to_vm_ir() {
    let (cmd,ir)=compile("io fun main(){var s:Set<Int> = MutableSet.new() s.add(3) for (i in s) {println(i)} exit()}");
    assert!(
        cmd.status.success(),
        "{}",
        String::from_utf8_lossy(&cmd.stderr)
    );
    let ir = ir.unwrap();
    let actors = ir["actors"].as_array().unwrap();
    let entry = actors.iter().find(|a| a["name"] == "main").unwrap();
    assert_eq!(
        entry["handlers"][0]["blocks"][0]["instrs"][0]["CallIo"]["func"],
        "main"
    );
    let functions = actors.iter().find(|a| a["name"] == "$functions").unwrap();
    let body = functions["handlers"][0]["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|b| b["instrs"].as_array().unwrap())
        .collect::<Vec<_>>();
    assert!(body.iter().any(|i| i["CallPure"]["func"] == "$iteration"));
    assert!(body.iter().any(|i| **i == "Exit"));
}
