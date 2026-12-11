use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrProgram {
    pub actors: Vec<IrActor>,
    #[serde(default)]
    pub messages: std::collections::BTreeMap<String, Vec<(String, String)>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrActor {
    pub name: String,
    pub fields: Vec<String>,
    #[serde(default)]
    pub field_types: std::collections::BTreeMap<String, String>,
    pub handlers: Vec<IrHandler>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrHandler {
    pub name: String,
    pub params: Vec<(String, String)>, // Name, Type
    pub local_count: usize,            // Number of local variables
    pub blocks: Vec<BasicBlock>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BasicBlock {
    pub id: usize,
    pub instrs: Vec<Instruction>,
    pub terminator: Terminator,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Instruction {
    Assign(usize, Value), // Local index, Value
    BinOp {
        result: usize, // Local index
        op: String,
        lhs: Value,
        rhs: Value,
    },
    CallPure {
        result: usize, // Local index
        func: String,
        args: Vec<Value>,
    },
    CallIo {
        result: usize, // Local index
        func: String,
        args: Vec<Value>,
    },
    CallMethod {
        result: usize, // Local index
        target: usize, // Local index of the object (collection)
        method: String,
        args: Vec<Value>,
    },
    SwLoad {
        result: usize,
        collection: usize, // Local index of collection
        index: usize,      // Local index of key/index
    },
    SwStore {
        collection: usize, // Local index of collection
        index: usize,      // Local index of key/index
        value: usize,      // Local index of value
    },
    CreateMessage {
        result: usize,
        type_name: String,
        field_values: Vec<(String, Value)>, // (field_name, value) pairs
    },
    GetField {
        result: usize,
        target: Value,
        field_name: String,
    },
    Spawn {
        result: usize,
        actor_type: String,
        args: Vec<Value>,
    },
    Send {
        target: Value,
        message: Value,
    },
    Ask {
        result: usize,
        target: Value,
        message: Value,
    },
    LoadState {
        result: usize,
        field: String,
    },
    StoreState {
        field: String,
        value: Value,
    },
    Exit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Terminator {
    Return(Option<Value>),
    Jump(usize),
    JumpCond(Value, usize, usize), // cond, true_block, false_block
}

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Value {
    ConstInt(i64),
    ConstString(String),
    ConstBool(bool),
    Local(usize), // Local variable index
    #[serde(skip)]
    Future(u64),
    ConstFloat32(u32),
    ConstFloat64(u64),
    Buffer(crate::compute::Buffer),

    // Collections
    List(Vec<Value>),
    Map(#[serde(with = "ordered_map")] HashMap<Value, Value>),
    Set(#[serde(with = "ordered_set")] HashSet<Value>),

    // Structured Messages
    Message {
        type_name: String,
        fields: std::collections::BTreeMap<String, Box<Value>>,
    },
    ActorRef(String),              // Actor ID
    Entry(Box<Value>, Box<Value>), // Key, Value
}

impl Hash for Value {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Value::ConstFloat32(bits) => bits.hash(state),
            Value::ConstFloat64(bits) => bits.hash(state),
            Value::Buffer(buffer) => buffer.hash(state),
            Value::ConstInt(i) => {
                0u8.hash(state);
                i.hash(state);
            }
            Value::ConstString(s) => {
                1u8.hash(state);
                s.hash(state);
            }
            Value::ConstBool(b) => {
                2u8.hash(state);
                b.hash(state);
            }
            Value::Local(l) => {
                3u8.hash(state);
                l.hash(state);
            }
            Value::Future(f) => {
                4u8.hash(state);
                f.hash(state);
            }
            Value::List(l) => {
                5u8.hash(state);
                l.hash(state);
            }
            Value::Message { type_name, .. } => {
                6u8.hash(state);
                type_name.hash(state);
            }
            Value::Map(_) => {
                10u8.hash(state);
            }
            Value::Set(_) => {
                11u8.hash(state);
            }
            Value::ActorRef(id) => {
                7u8.hash(state);
                id.hash(state);
            }
            Value::Entry(k, v) => {
                8u8.hash(state);
                k.hash(state);
                v.hash(state);
            }
        }
    }
}

// Checkpoint JSON stores maps as key-value pairs, because language keys can be
// structured values. Canonical ordering also defines deterministic iteration.
pub fn sorted_values<'a, T>(
    values: impl Iterator<Item = (&'a Value, T)>,
) -> Result<Vec<(&'a Value, T)>, serde_json::Error> {
    let mut ordered = values
        .map(|(key, value)| Ok((serde_json::to_vec(key)?, key, value)))
        .collect::<Result<Vec<_>, serde_json::Error>>()?;
    ordered.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(ordered
        .into_iter()
        .map(|(_, key, value)| (key, value))
        .collect())
}
mod ordered_map {
    use super::*;
    pub fn serialize<S: serde::Serializer>(
        map: &HashMap<Value, Value>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        sorted_values(map.iter())
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> Result<HashMap<Value, Value>, D::Error> {
        let entries = Vec::<(Value, Value)>::deserialize(d)?;
        let mut result = HashMap::with_capacity(entries.len());
        for (key, value) in entries {
            if result.insert(key, value).is_some() {
                return Err(serde::de::Error::custom("duplicate map key"));
            }
        }
        Ok(result)
    }
}
mod ordered_set {
    use super::*;
    pub fn serialize<S: serde::Serializer>(
        set: &HashSet<Value>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        // Stable across HashSet seeds and across controller processes.
        let values =
            sorted_values(set.iter().map(|v| (v, ()))).map_err(serde::ser::Error::custom)?;
        values
            .into_iter()
            .map(|(key, ())| key)
            .collect::<Vec<_>>()
            .serialize(serializer)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<HashSet<Value>, D::Error> {
        let values = Vec::<Value>::deserialize(d)?;
        let len = values.len();
        let set = values.into_iter().collect::<HashSet<_>>();
        if set.len() != len {
            return Err(serde::de::Error::custom("duplicate set entry"));
        }
        Ok(set)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn checkpoint_orders_composite_keys_independently_of_insertion_order() {
        let key = Value::Message {
            type_name: "Key".into(),
            fields: [("k".into(), Box::new(Value::ConstInt(1)))]
                .into_iter()
                .collect(),
        };
        let other = Value::List(vec![Value::ConstInt(2)]);
        let entries = [(key.clone(), other.clone()), (other, key)];
        let make = |reverse: bool| {
            let mut map = HashMap::new();
            for i in if reverse { [1, 0] } else { [0, 1] } {
                let (k, v) = &entries[i];
                map.insert(
                    k.clone(),
                    Value::Set([k.clone(), v.clone()].into_iter().collect()),
                );
            }
            Value::Map(map)
        };
        let snapshot = serde_json::to_vec(&make(false)).unwrap();
        assert_eq!(snapshot, serde_json::to_vec(&make(true)).unwrap());
        assert_eq!(
            serde_json::from_slice::<Value>(&snapshot).unwrap(),
            make(false)
        );
    }
}
