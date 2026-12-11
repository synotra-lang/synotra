//! Signatures for VM operations that have no Synotra function body.
use crate::ast::Type;
use crate::sema::SymbolTable;
use Type::*;

pub fn is_io(name: &str) -> bool {
    matches!(
        name,
        "askAsync"
            | "await"
            | "awaitResult"
            | "cancelAsk"
            | "trySend"
            | "task"
            | "cancelTask"
            | "selfRef"
            | "ownerGeneration"
            | "wallMillis"
            | "monoMillis"
            | "simTime"
            | "randomInt"
            | "stopActor"
            | "isStopped"
            | "watch"
            | "afterReal"
            | "afterSim"
            | "print"
            | "println"
            | "exit"
    )
}

pub fn reserved(name: &str) -> bool {
    is_io(name)
        || matches!(
            name,
            "array"
                | "some"
                | "none"
                | "ok"
                | "err"
                | "unwrap"
                | "isSome"
                | "isOk"
                | "errorOf"
                | "buffer32"
                | "buffer64"
                | "getNumber"
                | "float32"
                | "float64"
                | "randomNext"
                | "spawn"
        )
}

pub fn check(
    name: &str,
    args: &[Type],
    symbols: &SymbolTable,
) -> Result<Type, std::string::String> {
    let output = match (name, args) {
        ("askAsync", [target, msg, Int]) => {
            Type::generic("Future", vec![symbols.reply(target, msg)?])
        }
        ("trySend", [target, msg]) => {
            symbols.reply(target, msg)?;
            Bool
        }
        ("afterReal" | "afterSim", [target, msg, Int]) => {
            symbols.reply(target, msg)?;
            Unit
        }
        ("await" | "awaitResult" | "cancelAsk", [Generic(kind, ts)])
            if kind == "Future" && ts.len() == 1 =>
        {
            match name {
                "await" => ts[0].clone(),
                "awaitResult" => Type::generic("Result", vec![ts[0].clone(), String]),
                _ => Bool,
            }
        }
        ("selfRef", []) => symbols.self_type()?,
        ("stopActor" | "watch", [ActorRef(_)]) => Unit,
        ("isStopped", [ActorRef(_)]) => Bool,
        ("ownerGeneration" | "wallMillis" | "monoMillis" | "simTime" | "randomInt", []) => Int,
        ("task", [String, Buffer, Buffer, Int, Int, Int, Int, String])
        | ("task", [String, Buffer, Buffer, Int, Int, Int, Int, String, Int]) => Int,
        ("cancelTask", [Int]) => Bool,
        ("randomNext", [Int]) => Int,
        ("print" | "println", [_]) | ("exit", []) => Unit,
        ("float32" | "float64", [ty]) if ty.numeric() => {
            if name == "float32" {
                Float32
            } else {
                Float64
            }
        }
        ("getNumber", [Buffer, Int, Int]) => Float64,
        ("buffer32" | "buffer64", [Int, Int, values @ ..]) if values.iter().all(Type::numeric) => {
            Buffer
        }
        ("array", [first, rest @ ..]) if rest.iter().all(|item| item == first) => {
            Type::generic("Array", vec![first.clone()])
        }
        ("some", [ty]) => Type::generic("Option", vec![ty.clone()]),
        ("none", []) => Type::generic("Option", vec![Unknown]),
        ("ok", [ty]) => Type::generic("Result", vec![ty.clone(), String]),
        ("err", [String]) => Type::generic("Result", vec![Unknown, String]),
        ("isSome", [Generic(kind, _)]) if kind == "Option" => Bool,
        ("isOk", [Generic(kind, _)]) if kind == "Result" => Bool,
        ("errorOf", [Generic(kind, ts)]) if kind == "Result" && ts.len() == 2 => ts[1].clone(),
        ("unwrap", [Generic(kind, ts)])
            if matches!(kind.as_str(), "Option" | "Result")
                && !ts.is_empty()
                && ts[0] != Unknown =>
        {
            ts[0].clone()
        }
        _ => {
            return Err(format!(
                "Invalid arguments to {name}({})",
                args.iter().map(Type::name).collect::<Vec<_>>().join(", ")
            ))
        }
    };
    Ok(output)
}
