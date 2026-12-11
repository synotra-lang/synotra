use crate::ast::BinaryOp;
use crate::ast::*;
use crate::ir::Instruction;
use crate::ir::Terminator;
use crate::ir::*;
use crate::sema::{Symbol, SymbolTable};
use std::collections::HashMap;

pub struct Codegen<'a> {
    blocks: Vec<BasicBlock>,
    current_block_idx: usize,
    locals_map: HashMap<String, usize>,
    next_local_id: usize,
    current_actor: String,
    fields: &'a [String],
    symbols: &'a SymbolTable,
}

impl<'a> Codegen<'a> {
    pub fn new(actor_name: String, fields: &'a [String], symbols: &'a SymbolTable) -> Self {
        Codegen {
            blocks: Vec::new(),
            current_block_idx: 0,
            locals_map: HashMap::new(),
            next_local_id: 0,
            current_actor: actor_name,
            fields,
            symbols,
        }
    }

    pub fn get_or_alloc_local(&mut self, name: &str) -> usize {
        if let Some(&id) = self.locals_map.get(name) {
            id
        } else {
            let id = self.next_local_id;
            self.locals_map.insert(name.to_string(), id);
            self.next_local_id += 1;
            id
        }
    }

    fn alloc_temp(&mut self) -> usize {
        let id = self.next_local_id;
        self.next_local_id += 1;
        id
    }

    fn value_to_local_idx(&mut self, val: Value) -> usize {
        match val {
            Value::Local(idx) => idx,
            _ => {
                let idx = self.alloc_temp();
                self.current_block_mut()
                    .instrs
                    .push(Instruction::Assign(idx, val));
                idx
            }
        }
    }

    fn new_block(&mut self) {
        let idx = self.blocks.len();
        self.blocks.push(BasicBlock {
            id: idx,
            instrs: Vec::new(),
            terminator: Terminator::Jump(999999), // Placeholder, should be overwritten
        });
        self.current_block_idx = idx;
    }

    fn new_block_index(&mut self) -> usize {
        let idx = self.blocks.len();
        self.blocks.push(BasicBlock {
            id: idx,
            instrs: Vec::new(),
            terminator: Terminator::Jump(999999), // Placeholder
        });
        idx
    }

    fn switch_to_block(&mut self, idx: usize) {
        self.current_block_idx = idx;
    }

    pub fn current_block_mut(&mut self) -> &mut BasicBlock {
        &mut self.blocks[self.current_block_idx]
    }

    pub fn initializer(mut self, params: &[Param], fields: &[&FieldDef]) -> IrHandler {
        self.new_block();
        for param in params {
            let local = self.get_or_alloc_local(&param.name);
            self.current_block_mut()
                .instrs
                .push(Instruction::StoreState {
                    field: param.name.clone(),
                    value: Value::Local(local),
                });
        }
        for field in fields {
            let value = self.gen_expr(&field.init);
            self.current_block_mut()
                .instrs
                .push(Instruction::StoreState {
                    field: field.name.clone(),
                    value,
                });
        }
        self.finish("$init", params)
    }

    pub fn generate(mut self, func: &FunctionDef) -> IrHandler {
        for param in &func.params {
            self.get_or_alloc_local(&param.name);
        }
        self.new_block();
        self.block(&func.body);
        self.finish(&func.name, &func.params)
    }

    fn finish(mut self, name: &str, params: &[Param]) -> IrHandler {
        for block in &mut self.blocks {
            if matches!(block.terminator, Terminator::Jump(999999)) {
                block.terminator = Terminator::Return(None);
            }
        }
        IrHandler {
            name: name.to_owned(),
            params: params
                .iter()
                .map(|p| (p.name.clone(), p.ty.name()))
                .collect(),
            local_count: self.next_local_id,
            blocks: self.blocks,
        }
    }

    fn block(&mut self, block: &Block) {
        let saved = self.locals_map.clone();
        for stmt in &block.stmts {
            if !matches!(
                self.current_block_mut().terminator,
                Terminator::Jump(999999)
            ) {
                break;
            }
            self.gen_stmt(stmt);
        }
        self.locals_map = saved;
    }

    fn state_field(&self, name: &str) -> bool {
        !self.locals_map.contains_key(name) && self.fields.iter().any(|field| field == name)
    }

    fn declare(&mut self, name: &str) -> usize {
        let local = self.alloc_temp();
        self.locals_map.insert(name.to_owned(), local);
        local
    }

    fn gen_stmt(&mut self, stmt: &Stmt) {
        match &stmt.kind {
            StmtKind::Let(name, _, expr) => {
                let val = self.gen_expr(expr);
                let idx = self.declare(name);
                self.current_block_mut()
                    .instrs
                    .push(Instruction::Assign(idx, val));
            }
            StmtKind::Var(name, ty_opt, expr_opt) => {
                let val = if let Some(expr) = expr_opt {
                    // Has initializer - use it
                    self.gen_expr(expr)
                } else {
                    // No initializer - use default value based on type
                    // For now, default to 0 for Int, empty string for String, etc.
                    match ty_opt {
                        Some(Type::Int) => Value::ConstInt(0),
                        Some(Type::String) => Value::ConstString("".to_string()),
                        Some(Type::Bool) => Value::ConstBool(false),
                        _ => Value::ConstInt(0), // Fallback default
                    }
                };
                let idx = self.declare(name);
                self.current_block_mut()
                    .instrs
                    .push(Instruction::Assign(idx, val));
            }
            StmtKind::Assign(name, expr) => {
                let val = self.gen_expr(expr);
                if self.state_field(name) {
                    self.current_block_mut()
                        .instrs
                        .push(Instruction::StoreState {
                            field: name.clone(),
                            value: val,
                        });
                    return;
                }
                let idx = self.get_or_alloc_local(name);
                self.current_block_mut()
                    .instrs
                    .push(Instruction::Assign(idx, val));
            }
            StmtKind::AssignIndex(name, index, value) => {
                let field = self.state_field(name);
                let collection_idx = if field {
                    let result = self.alloc_temp();
                    self.current_block_mut()
                        .instrs
                        .push(Instruction::LoadState {
                            result,
                            field: name.clone(),
                        });
                    result
                } else {
                    self.get_or_alloc_local(name)
                };
                let index_val = self.gen_expr(index);
                let value_val = self.gen_expr(value);

                let index_idx = self.value_to_local_idx(index_val);
                let value_idx = self.value_to_local_idx(value_val);

                self.current_block_mut().instrs.push(Instruction::SwStore {
                    collection: collection_idx,
                    index: index_idx,
                    value: value_idx,
                });
                if field {
                    self.current_block_mut()
                        .instrs
                        .push(Instruction::StoreState {
                            field: name.clone(),
                            value: Value::Local(collection_idx),
                        });
                }
            }
            StmtKind::Expr(expr) => {
                self.gen_expr(expr);
            }
            StmtKind::Return(expr) => {
                let val = expr.as_ref().map(|e| self.gen_expr(e));
                self.current_block_mut().terminator = Terminator::Return(val);
            }
            StmtKind::If(cond, then_block, else_block) => {
                let cond_val = self.gen_expr(cond);

                let then_idx = self.new_block_index();
                let else_idx = self.new_block_index();
                let merge_idx = self.new_block_index();

                // Jump from current
                let false_target = if else_block.is_some() {
                    else_idx
                } else {
                    merge_idx
                };
                self.current_block_mut().terminator =
                    Terminator::JumpCond(cond_val, then_idx, false_target);

                // Then block
                self.switch_to_block(then_idx);
                self.block(then_block);
                // Jump to merge if no explicit return
                if matches!(
                    self.current_block_mut().terminator,
                    Terminator::Jump(999999)
                ) {
                    self.current_block_mut().terminator = Terminator::Jump(merge_idx);
                }

                // Else block
                if let Some(else_block) = else_block {
                    self.switch_to_block(else_idx);
                    self.block(else_block);
                    // Jump to merge if no explicit return
                    if matches!(
                        self.current_block_mut().terminator,
                        Terminator::Jump(999999)
                    ) {
                        self.current_block_mut().terminator = Terminator::Jump(merge_idx);
                    }
                }

                // Merge block
                self.switch_to_block(merge_idx);
            }
            StmtKind::While(cond, body) => {
                let header_idx = self.new_block_index();
                let body_idx = self.new_block_index();
                let exit_idx = self.new_block_index();

                // Jump to header
                self.current_block_mut().terminator = Terminator::Jump(header_idx);

                // Header: check condition
                self.switch_to_block(header_idx);
                let cond_val = self.gen_expr(cond);
                self.current_block_mut().terminator =
                    Terminator::JumpCond(cond_val, body_idx, exit_idx);

                // Body
                self.switch_to_block(body_idx);
                self.block(body);
                if matches!(
                    self.current_block_mut().terminator,
                    Terminator::Jump(999999)
                ) {
                    self.current_block_mut().terminator = Terminator::Jump(header_idx);
                }

                // Exit
                self.switch_to_block(exit_idx);
            }
            StmtKind::For(iter, start, end, body) => {
                // Desugar to while loop:
                // var iter = start
                // while (iter < end) { ...; iter = iter + 1 }

                // Init
                let start_val = self.gen_expr(start);
                let end_value = self.gen_expr(end);
                let end_idx = self.alloc_temp();
                self.current_block_mut()
                    .instrs
                    .push(Instruction::Assign(end_idx, end_value));
                let saved = self.locals_map.clone();
                let iter_idx = self.declare(iter);
                self.current_block_mut()
                    .instrs
                    .push(Instruction::Assign(iter_idx, start_val));

                let header_idx = self.new_block_index();
                let body_idx = self.new_block_index();
                let exit_idx = self.new_block_index();

                self.current_block_mut().terminator = Terminator::Jump(header_idx);

                // Header: iter < end
                self.switch_to_block(header_idx);
                let end_val = Value::Local(end_idx);
                let iter_val = Value::Local(iter_idx);
                let cond_res = self.alloc_temp();
                self.current_block_mut().instrs.push(Instruction::BinOp {
                    result: cond_res,
                    op: "lt".to_string(),
                    lhs: iter_val.clone(),
                    rhs: end_val,
                });
                self.current_block_mut().terminator =
                    Terminator::JumpCond(Value::Local(cond_res), body_idx, exit_idx);

                // Body
                self.switch_to_block(body_idx);
                self.block(body);

                if matches!(
                    self.current_block_mut().terminator,
                    Terminator::Jump(999999)
                ) {
                    // Increment
                    let inc_res = self.alloc_temp();
                    self.current_block_mut().instrs.push(Instruction::BinOp {
                        result: inc_res,
                        op: "add".to_string(),
                        lhs: Value::Local(iter_idx),
                        rhs: Value::ConstInt(1),
                    });
                    self.current_block_mut()
                        .instrs
                        .push(Instruction::Assign(iter_idx, Value::Local(inc_res)));

                    self.current_block_mut().terminator = Terminator::Jump(header_idx);
                }
                self.locals_map = saved;
                // Exit
                self.switch_to_block(exit_idx);
            }
            StmtKind::ForEach(iter, collection, body) => {
                // 1. Evaluate collection
                let col_val = self.gen_expr(collection);
                let col_idx = self.alloc_temp();
                self.current_block_mut().instrs.push(Instruction::CallPure {
                    result: col_idx,
                    func: "$iteration".into(),
                    args: vec![col_val],
                });

                // 2. Init index = 0
                let idx_idx = self.alloc_temp();
                self.current_block_mut()
                    .instrs
                    .push(Instruction::Assign(idx_idx, Value::ConstInt(0)));

                // 3. Get size
                let len_res = self.alloc_temp();
                self.current_block_mut()
                    .instrs
                    .push(Instruction::CallMethod {
                        result: len_res,
                        target: col_idx,
                        method: "size".to_string(),
                        args: vec![],
                    });
                let len_val = Value::Local(len_res);

                // 4. Loop Header
                let header_idx = self.new_block_index();
                let body_idx = self.new_block_index();
                let exit_idx = self.new_block_index();

                self.current_block_mut().terminator = Terminator::Jump(header_idx);

                // Header: idx < len
                self.switch_to_block(header_idx);
                let cond_res = self.alloc_temp();
                self.current_block_mut().instrs.push(Instruction::BinOp {
                    result: cond_res,
                    op: "lt".to_string(),
                    lhs: Value::Local(idx_idx),
                    rhs: len_val.clone(),
                });
                self.current_block_mut().terminator =
                    Terminator::JumpCond(Value::Local(cond_res), body_idx, exit_idx);

                // Body
                self.switch_to_block(body_idx);

                // var iter = col.get(idx)
                let saved = self.locals_map.clone();
                let iter_local = self.declare(iter);
                self.current_block_mut()
                    .instrs
                    .push(Instruction::CallMethod {
                        result: iter_local,
                        target: col_idx,
                        method: "get".to_string(),
                        args: vec![Value::Local(idx_idx)],
                    });

                // Body stmts
                self.block(body);

                if matches!(
                    self.current_block_mut().terminator,
                    Terminator::Jump(999999)
                ) {
                    // Increment index
                    let inc_res = self.alloc_temp();
                    self.current_block_mut().instrs.push(Instruction::BinOp {
                        result: inc_res,
                        op: "add".to_string(),
                        lhs: Value::Local(idx_idx),
                        rhs: Value::ConstInt(1),
                    });
                    self.current_block_mut()
                        .instrs
                        .push(Instruction::Assign(idx_idx, Value::Local(inc_res)));

                    self.current_block_mut().terminator = Terminator::Jump(header_idx);
                }
                self.locals_map = saved;
                // Exit
                self.switch_to_block(exit_idx);
            }
        }
    }
    pub fn gen_expr(&mut self, expr: &Expr) -> Value {
        match &expr.kind {
            ExprKind::Literal(lit) => match lit {
                Literal::Int(i) => Value::ConstInt(*i),
                Literal::Float64(bits) => Value::ConstFloat64(*bits),
                Literal::String(s) => Value::ConstString(s.clone()),
                Literal::Bool(b) => Value::ConstBool(*b),
            },
            ExprKind::Variable(name) => {
                if self.state_field(name) {
                    let result = self.alloc_temp();
                    self.current_block_mut()
                        .instrs
                        .push(Instruction::LoadState {
                            result,
                            field: name.clone(),
                        });
                    return Value::Local(result);
                }
                let idx = self.get_or_alloc_local(name);
                Value::Local(idx)
            }
            ExprKind::BinaryOp(lhs, op, rhs) => {
                let l = self.gen_expr(lhs);
                let r = self.gen_expr(rhs);
                let res = self.alloc_temp();

                let op_str = match op {
                    BinaryOp::Add => "add",
                    BinaryOp::Sub => "sub",
                    BinaryOp::Mul => "mul",
                    BinaryOp::Div => "div",
                    BinaryOp::Eq => "eq",
                    BinaryOp::Ne => "ne",
                    BinaryOp::Lt => "lt",
                    BinaryOp::Le => "le",
                    BinaryOp::Gt => "gt",
                    BinaryOp::Ge => "ge",
                };

                self.current_block_mut().instrs.push(Instruction::BinOp {
                    result: res,
                    op: op_str.to_string(),
                    lhs: l,
                    rhs: r,
                });
                Value::Local(res)
            }
            ExprKind::Index(target, index) => {
                let target_val = self.gen_expr(target);
                let index_val = self.gen_expr(index);

                let collection_idx = self.value_to_local_idx(target_val);
                let index_idx = self.value_to_local_idx(index_val);

                let res = self.alloc_temp();
                self.current_block_mut().instrs.push(Instruction::SwLoad {
                    result: res,
                    collection: collection_idx,
                    index: index_idx,
                });
                Value::Local(res)
            }
            ExprKind::Call(target, method, args) => {
                // Handle static calls for collections (e.g. List.new())
                if let ExprKind::Variable(name) = &target.kind {
                    if method == "new"
                        && matches!(name.as_str(), "List" | "MutableMap" | "MutableSet")
                    {
                        let func_name = format!("{}.{}", name, method);
                        let res = self.alloc_temp();
                        self.current_block_mut().instrs.push(Instruction::CallPure {
                            result: res,
                            func: func_name,
                            args: vec![], // Constructors usually don't take args for now
                        });
                        return Value::Local(res);
                    }
                }

                let global = matches!(&target.kind, ExprKind::Variable(name) if name == "$scope");
                if global && method == "exit" {
                    self.current_block_mut().instrs.push(Instruction::Exit);
                    return Value::ConstInt(0);
                }
                if global || method == "askAsync" {
                    let mut values = Vec::new();
                    if !global {
                        values.push(self.gen_expr(target));
                    }
                    values.extend(args.iter().map(|a| self.gen_expr(a)));
                    let result = self.alloc_temp();
                    let func = method.clone();
                    let io = crate::builtins::is_io(method)
                        || self.symbols.io_function(&self.current_actor, method);
                    let instruction = if io {
                        Instruction::CallIo {
                            result,
                            func,
                            args: values,
                        }
                    } else {
                        Instruction::CallPure {
                            result,
                            func,
                            args: values,
                        }
                    };
                    self.current_block_mut().instrs.push(instruction);
                    return Value::Local(result);
                }

                let target_value = self.gen_expr(target);
                let target_idx = self.value_to_local_idx(target_value);
                let args = args.iter().map(|a| self.gen_expr(a)).collect();
                let result = self.alloc_temp();
                self.current_block_mut()
                    .instrs
                    .push(Instruction::CallMethod {
                        result,
                        target: target_idx,
                        method: method.clone(),
                        args,
                    });
                if matches!(
                    method.as_str(),
                    "add" | "put" | "remove" | "clear" | "addAll" | "putAll"
                ) {
                    if let ExprKind::Variable(name) = &target.kind {
                        if self.state_field(name) {
                            self.current_block_mut()
                                .instrs
                                .push(Instruction::StoreState {
                                    field: name.clone(),
                                    value: Value::Local(target_idx),
                                });
                        }
                    }
                }
                Value::Local(result)
            }
            ExprKind::Ask { target, message } => {
                let target_val = self.gen_expr(target);
                let msg_val = self.gen_expr(message);
                let result_idx = self.alloc_temp();

                self.current_block_mut().instrs.push(Instruction::Ask {
                    result: result_idx,
                    target: target_val,
                    message: msg_val,
                });

                Value::Local(result_idx)
            }
            ExprKind::Spawn { actor_type, args } => {
                // Generate argument values
                let arg_values: Vec<Value> = args.iter().map(|arg| self.gen_expr(arg)).collect();

                // Allocate local for the result ActorRef
                let result_idx = self.alloc_temp();

                // Emit Spawn instruction
                self.current_block_mut().instrs.push(Instruction::Spawn {
                    result: result_idx,
                    actor_type: actor_type.clone(),
                    args: arg_values,
                });

                Value::Local(result_idx)
            }
            ExprKind::Send { target, message } => {
                let target_val = self.gen_expr(target);
                let msg_val = self.gen_expr(message);

                self.current_block_mut().instrs.push(Instruction::Send {
                    target: target_val,
                    message: msg_val,
                });

                Value::ConstInt(0)
            }
            ExprKind::FieldAccess(target, field_name) => {
                let target_val = self.gen_expr(target);
                let result_idx = self.alloc_temp();

                self.current_block_mut().instrs.push(Instruction::GetField {
                    result: result_idx,
                    target: target_val,
                    field_name: field_name.clone(),
                });

                Value::Local(result_idx)
            }
            ExprKind::Construct {
                name,
                args,
                field_names: _,
            } => {
                // Get field names from symbol table
                let field_names =
                    if let Some(Symbol::DataMessage(fields)) = self.symbols.lookup(name) {
                        fields
                            .iter()
                            .map(|(name, _)| name.clone())
                            .collect::<Vec<_>>()
                    } else {
                        // Fallback: use field_0, field_1, etc. if not found
                        (0..args.len()).map(|i| format!("field_{}", i)).collect()
                    };

                // Generate (field_name, value) pairs
                let mut field_pairs = Vec::new();
                for (field_name, arg) in field_names.iter().zip(args.iter()) {
                    field_pairs.push((field_name.clone(), self.gen_expr(arg)));
                }

                // Allocate local for the result
                let result_idx = self.alloc_temp();

                // Emit CreateMessage instruction with field pairs
                self.current_block_mut()
                    .instrs
                    .push(Instruction::CreateMessage {
                        result: result_idx,
                        type_name: name.clone(),
                        field_values: field_pairs, // (field_name, value) pairs
                    });

                Value::Local(result_idx)
            }
        }
    }
}
