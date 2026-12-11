use crate::ast::*;
use crate::error::{CompileError, ErrorKind};
use std::collections::HashMap;

/// Collects errors and warnings during semantic analysis
#[derive(Debug, Clone)]
pub struct ErrorCollector {
    pub errors: Vec<CompileError>,
    pub warnings: Vec<CompileError>,
}

impl ErrorCollector {
    pub fn new() -> Self {
        ErrorCollector {
            errors: Vec::new(),
            warnings: Vec::new(),
        }
    }

    pub fn push(&mut self, error: CompileError) {
        use crate::error::ErrorLevel;
        match error.level {
            ErrorLevel::Error => self.errors.push(error),
            ErrorLevel::Warning => self.warnings.push(error),
        }
    }

    pub fn push_error(&mut self, error: CompileError) {
        self.errors.push(error);
    }

    pub fn push_warning(&mut self, warning: CompileError) {
        self.warnings.push(warning);
    }

    pub fn has_errors(&self) -> bool {
        !self.errors.is_empty()
    }

    pub fn has_warnings(&self) -> bool {
        !self.warnings.is_empty()
    }

    pub fn to_result(&self) -> Result<(), Vec<CompileError>> {
        if self.has_errors() {
            Err(self.errors.clone())
        } else {
            Ok(())
        }
    }

    pub fn all_messages(&self) -> Vec<CompileError> {
        let mut all = self.errors.clone();
        all.extend(self.warnings.clone());
        all
    }
}

#[derive(Debug, Clone)]
pub struct SymbolTable {
    scopes: Vec<HashMap<String, Symbol>>,
    methods: HashMap<(String, String), Symbol>,
    routes: HashMap<(String, String), Type>,
    constructors: HashMap<String, Vec<Type>>,
    current_actor: Option<String>,
    return_type: Type,
    fields: std::collections::HashSet<String>,
}

#[derive(Debug, Clone)]
pub enum Symbol {
    Variable(Type, bool, bool), // Type, is_mutable, is_initialized
    Function(Vec<Type>, Option<Type>, bool), // Params, Return, is_io
    Actor(String),
    Message(String),
    DataMessage(Vec<(String, Type)>), // Fields with types
}

impl SymbolTable {
    pub fn new() -> Self {
        SymbolTable {
            scopes: vec![HashMap::new()],
            methods: HashMap::new(),
            routes: HashMap::new(),
            constructors: HashMap::new(),
            current_actor: None,
            return_type: Type::Unit,
            fields: Default::default(),
        }
    }

    pub fn reply(&self, target: &Type, message: &Type) -> Result<Type, String> {
        if let (Type::ActorRef(actor), Type::UserDefined(request)) = (target, message) {
            if system_event(request) {
                return Err(format!("{request} is a runtime event"));
            }
            if let Type::UserDefined(actor) = actor.as_ref() {
                if let Some(ty) = self.routes.get(&(actor.clone(), request.clone())) {
                    return Ok(ty.clone());
                }
            }
        }
        Err(format!(
            "{} does not accept request {}",
            target.name(),
            message.name()
        ))
    }

    pub fn self_type(&self) -> Result<Type, String> {
        self.current_actor
            .as_ref()
            .map(|a| Type::ActorRef(Box::new(Type::UserDefined(a.clone()))))
            .ok_or_else(|| "selfRef requires an owning actor".into())
    }

    pub fn io_function(&self, actor: &str, name: &str) -> bool {
        matches!(
            self.methods
                .get(&(actor.to_owned(), name.to_owned()))
                .or_else(|| self.lookup(name)),
            Some(Symbol::Function(_, _, true))
        )
    }

    pub fn enter_scope(&mut self) {
        self.scopes.push(HashMap::new());
    }

    pub fn exit_scope(&mut self) {
        self.scopes.pop();
    }

    pub fn all_symbols(&self) -> Vec<String> {
        let mut symbols = Vec::new();
        for scope in &self.scopes {
            for key in scope.keys() {
                symbols.push(key.clone());
            }
        }
        symbols
    }

    pub fn insert(&mut self, name: String, symbol: Symbol) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name, symbol);
        }
    }

    pub fn lookup(&self, name: &str) -> Option<&Symbol> {
        for scope in self.scopes.iter().rev() {
            if let Some(symbol) = scope.get(name) {
                return Some(symbol);
            }
        }
        None
    }

    /// Check if a name exists in the current (innermost) scope only
    pub fn lookup_in_current_scope(&self, name: &str) -> Option<&Symbol> {
        self.scopes.last().and_then(|scope| scope.get(name))
    }

    pub fn update(&mut self, name: &str, new_symbol: Symbol) -> bool {
        for scope in self.scopes.iter_mut().rev() {
            if scope.contains_key(name) {
                scope.insert(name.to_string(), new_symbol);
                return true;
            }
        }
        false
    }

    pub fn get_initialization_snapshot(&self) -> Vec<Vec<(String, bool)>> {
        self.scopes
            .iter()
            .map(|scope| {
                scope
                    .iter()
                    .filter_map(|(name, sym)| {
                        if let Symbol::Variable(_, _, init) = sym {
                            Some((name.clone(), *init))
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .collect()
    }

    pub fn restore_initialization_snapshot(&mut self, snapshot: &Vec<Vec<(String, bool)>>) {
        for (i, scope_snapshot) in snapshot.iter().enumerate() {
            if i < self.scopes.len() {
                let scope = &mut self.scopes[i];
                for (name, init) in scope_snapshot {
                    if let Some(Symbol::Variable(_, _, ref mut current_init)) = scope.get_mut(name)
                    {
                        *current_init = *init;
                    }
                }
            }
        }
    }

    pub fn set_initialization(&mut self, init_snapshot: Vec<Vec<(String, bool)>>) {
        for (scope, snapshot) in self.scopes.iter_mut().zip(init_snapshot.iter()) {
            for (name, is_init) in snapshot {
                if let Some(Symbol::Variable(ty, is_mut, _)) = scope.get(name) {
                    scope.insert(
                        name.clone(),
                        Symbol::Variable(ty.clone(), *is_mut, *is_init),
                    );
                }
            }
        }
    }
}

/// Tracks usage of variables and functions for warning generation
#[derive(Debug, Clone)]
pub struct UsageTracker {
    /// Maps variable names to their definition spans
    variable_definitions: HashMap<String, crate::error::Span>,
    /// Set of variables that have been used
    variable_usages: std::collections::HashSet<String>,
    /// Maps function names to (span, is_io)
    function_definitions: HashMap<String, (crate::error::Span, bool)>,
    /// Set of functions that have been called
    function_calls: std::collections::HashSet<String>,
}

impl UsageTracker {
    pub fn new() -> Self {
        UsageTracker {
            variable_definitions: HashMap::new(),
            variable_usages: std::collections::HashSet::new(),
            function_definitions: HashMap::new(),
            function_calls: std::collections::HashSet::new(),
        }
    }

    /// Track a variable definition
    pub fn define_variable(&mut self, name: String, span: crate::error::Span) {
        // Skip underscore-prefixed variables (convention for intentionally unused)
        if !name.starts_with('_') {
            self.variable_definitions.insert(name, span);
        }
    }

    /// Track a variable usage
    pub fn use_variable(&mut self, name: &str) {
        self.variable_usages.insert(name.to_string());
    }

    /// Track a function definition
    pub fn define_function(&mut self, name: String, span: crate::error::Span, is_io: bool) {
        // Skip main and IO handlers
        if name != "main" && name != "run" {
            self.function_definitions.insert(name, (span, is_io));
        }
    }

    /// Track a function call
    pub fn call_function(&mut self, name: &str) {
        self.function_calls.insert(name.to_string());
    }

    /// Generate warnings for unused variables and functions
    pub fn generate_warnings(&self) -> Vec<CompileError> {
        let mut warnings = Vec::new();

        // Check for unused variables
        for (name, span) in &self.variable_definitions {
            if !self.variable_usages.contains(name) {
                warnings.push(
                    CompileError::warning(ErrorKind::UnusedVariable { name: name.clone() })
                        .with_span(*span),
                );
            }
        }

        // Check for unused pure functions (not IO functions)
        for (name, (span, is_io)) in &self.function_definitions {
            if !is_io && !self.function_calls.contains(name) {
                warnings.push(
                    CompileError::warning(ErrorKind::UnusedFunction { name: name.clone() })
                        .with_span(*span),
                );
            }
        }

        warnings
    }
}

fn levenshtein_distance(s1: &str, s2: &str) -> usize {
    let s1_len = s1.chars().count();
    let s2_len = s2.chars().count();
    let mut matrix = vec![vec![0; s2_len + 1]; s1_len + 1];

    for i in 0..=s1_len {
        matrix[i][0] = i;
    }
    for j in 0..=s2_len {
        matrix[0][j] = j;
    }

    for (i, c1) in s1.chars().enumerate() {
        for (j, c2) in s2.chars().enumerate() {
            let cost = if c1 == c2 { 0 } else { 1 };
            matrix[i + 1][j + 1] = std::cmp::min(
                std::cmp::min(matrix[i][j + 1] + 1, matrix[i + 1][j] + 1),
                matrix[i][j] + cost,
            );
        }
    }
    matrix[s1_len][s2_len]
}

fn find_suggestion(name: &str, symbols: &SymbolTable) -> Option<String> {
    let mut all_symbols = symbols.all_symbols();
    // Add built-in functions
    all_symbols.push("print".to_string());
    all_symbols.push("println".to_string());

    let mut best_match = None;
    let mut min_distance = usize::MAX;

    for symbol in all_symbols {
        let distance = levenshtein_distance(name, &symbol);
        if distance < min_distance {
            min_distance = distance;
            best_match = Some(symbol);
        }
    }

    // Threshold for suggestion (e.g., distance <= 3)
    if min_distance <= 3 && min_distance > 0 {
        best_match
    } else {
        None
    }
}

fn check_type_compatibility(expected: &Type, actual: &Type) -> bool {
    if expected == actual {
        return true;
    }
    match (expected, actual) {
        (Type::Unknown, _) => true,
        (_, Type::Unknown) => true,
        (Type::Int, Type::Int) => true,
        (Type::String, Type::String) => true,
        (Type::Bool, Type::Bool) => true,
        (Type::UserDefined(n1), Type::UserDefined(n2)) => n1 == n2,
        (Type::Generic(n1, args1), Type::Generic(n2, args2)) => {
            if n1 != n2 || args1.len() != args2.len() {
                return false;
            }
            for (a1, a2) in args1.iter().zip(args2.iter()) {
                if !check_type_compatibility(a1, a2) {
                    return false;
                }
            }
            true
        }
        (Type::ActorRef(t1), Type::ActorRef(t2)) => {
            // ActorRef types are compatible if their message types are compatible
            check_type_compatibility(t1, t2)
        }
        _ => false,
    }
}

fn error(text: impl Into<String>) -> CompileError {
    CompileError::from_kind(ErrorKind::Other {
        message: text.into(),
    })
}

fn known(ty: &Type) -> Result<Type, CompileError> {
    fn unresolved(ty: &Type) -> bool {
        match ty {
            Type::Unknown => true,
            Type::Generic(_, args) => args.iter().any(unresolved),
            Type::ActorRef(inner) => unresolved(inner),
            _ => false,
        }
    }
    if unresolved(ty) {
        Err(error(
            "Cannot infer the element type; add an explicit type annotation",
        ))
    } else {
        Ok(ty.clone())
    }
}

fn arguments(expected: &[Type], actual: &[Type]) -> Result<(), CompileError> {
    if expected.len() != actual.len() {
        return Err(CompileError::from_kind(ErrorKind::ArgumentCountMismatch {
            expected: expected.len(),
            found: actual.len(),
        }));
    }
    expected
        .iter()
        .zip(actual)
        .try_for_each(|(e, a)| require(e, a))
}

fn require(expected: &Type, actual: &Type) -> Result<(), CompileError> {
    if check_type_compatibility(expected, actual) {
        Ok(())
    } else {
        Err(CompileError::from_kind(ErrorKind::TypeMismatch {
            expected: expected.name(),
            found: actual.name(),
        }))
    }
}

fn validate_type(ty: &Type, symbols: &SymbolTable) -> Result<(), CompileError> {
    match ty {
        Type::ActorRef(actor) if !matches!(actor.as_ref(), Type::UserDefined(name) if symbols.constructors.contains_key(name)) => {
            Err(error(format!("Invalid actor type {}", ty.name())))
        }
        Type::UserDefined(name)
            if !matches!(symbols.lookup(name), Some(Symbol::DataMessage(_))) =>
        {
            Err(error(format!("Unknown data type {name}")))
        }
        Type::Generic(name, args) => {
            let count = match name.as_str() {
                "Option" | "Future" | "Array" | "List" | "Set" => 1,
                "Result" | "Map" | "Entry" => 2,
                _ => return Err(error(format!("Unknown generic type {name}"))),
            };
            if args.len() != count {
                return Err(error(format!("{name} expects {count} type arguments")));
            }
            args.iter().try_for_each(|ty| validate_type(ty, symbols))
        }
        Type::Unknown => Err(error("Missing or invalid type arguments")),
        _ => Ok(()),
    }
}

fn system_event(name: &str) -> bool {
    matches!(name, "TaskResult" | "ActorStopped")
}

fn always_returns(block: &Block) -> bool {
    block.stmts.iter().any(|stmt| match &stmt.kind {
        StmtKind::Return(_) => true,
        StmtKind::If(_, then, Some(other)) => always_returns(then) && always_returns(other),
        _ => false,
    })
}

pub fn analyze(program: &Program) -> Result<(SymbolTable, Vec<CompileError>), Vec<CompileError>> {
    let mut symbols = SymbolTable::new();
    let mut error_collector = ErrorCollector::new();
    let mut tracker = UsageTracker::new();

    use Type::*;
    symbols.insert(
        "TaskResult".into(),
        Symbol::DataMessage(vec![
            ("id".into(), Int),
            ("generation".into(), Int),
            ("inputVersion".into(), Int),
            ("stateVersion".into(), Int),
            ("modelVersion".into(), Int),
            ("value".into(), Buffer),
            ("error".into(), String),
        ]),
    );
    symbols.insert(
        "ActorStopped".into(),
        Symbol::DataMessage(vec![("actor".into(), String), ("reason".into(), String)]),
    );
    for def in &program.definitions {
        let (name, symbol) = match def {
            Definition::DataMessage(msg) => (
                &msg.name,
                Symbol::DataMessage(
                    msg.fields
                        .iter()
                        .map(|f| (f.name.clone(), f.field_type.clone()))
                        .collect(),
                ),
            ),
            Definition::Actor(actor) => {
                symbols.constructors.insert(
                    actor.name.clone(),
                    actor.params.iter().map(|p| p.ty.clone()).collect(),
                );
                (&actor.name, Symbol::Actor(actor.name.clone()))
            }
            Definition::Function(func) => {
                tracker.define_function(
                    func.name.clone(),
                    crate::error::Span::new(0, 0),
                    func.is_io,
                );
                (
                    &func.name,
                    Symbol::Function(
                        func.params.iter().map(|p| p.ty.clone()).collect(),
                        func.return_type.clone(),
                        func.is_io,
                    ),
                )
            }
            _ => continue,
        };
        if symbols.lookup(name).is_some()
            || crate::builtins::reserved(name)
            || matches!(
                name.as_str(),
                "Buffer" | "Int" | "Float32" | "Float64" | "String" | "Bool"
            )
        {
            error_collector.push(error(format!("Duplicate or reserved definition {name}")));
        }
        symbols.insert(name.clone(), symbol);
    }
    for def in &program.definitions {
        match def {
            Definition::DataMessage(msg) => {
                let mut names = std::collections::HashSet::new();
                for field in &msg.fields {
                    if !names.insert(&field.name) {
                        error_collector.push(error(format!("Duplicate field {}", field.name)));
                    }
                    if field.field_type.contains_future() {
                        error_collector.push(error("Futures are local to the requesting actor"));
                    }
                    if let Err(e) = validate_type(&field.field_type, &symbols) {
                        error_collector.push(e);
                    }
                }
            }
            Definition::Actor(actor) => {
                let mut names = std::collections::HashSet::new();
                for p in &actor.params {
                    if !names.insert(&p.name) {
                        error_collector
                            .push(error(format!("Duplicate constructor parameter {}", p.name)));
                    }
                    if p.ty.contains_future() {
                        error_collector.push(error("A future cannot cross an actor boundary"));
                    }
                    if let Err(e) = validate_type(&p.ty, &symbols) {
                        error_collector.push(e);
                    }
                }
                for member in &actor.members {
                    let name = match member {
                        ActorMember::Field(f) => &f.name,
                        ActorMember::Method(f) => {
                            symbols.methods.insert(
                                (actor.name.clone(), f.name.clone()),
                                Symbol::Function(
                                    f.params.iter().map(|p| p.ty.clone()).collect(),
                                    f.return_type.clone(),
                                    f.is_io,
                                ),
                            );
                            if let [Param {
                                ty: UserDefined(request),
                                ..
                            }] = f.params.as_slice()
                            {
                                if matches!(symbols.lookup(request), Some(Symbol::DataMessage(_))) {
                                    let response = f.return_type.clone().unwrap_or(Unit);
                                    if response.contains_future() {
                                        error_collector
                                            .push(error("A handler cannot reply with a future"));
                                    }
                                    if symbols
                                        .routes
                                        .insert((actor.name.clone(), request.clone()), response)
                                        .is_some()
                                    {
                                        error_collector.push(error(format!(
                                            "Ambiguous handlers for {} on {}",
                                            request, actor.name
                                        )));
                                    }
                                }
                            }
                            if crate::builtins::reserved(&f.name) {
                                error_collector
                                    .push(error(format!("Reserved function name {}", f.name)));
                            }
                            &f.name
                        }
                    };
                    if !names.insert(name) {
                        error_collector.push(error(format!("Duplicate actor member {name}")));
                    }
                }
            }
            _ => {}
        }
    }
    // 2. Analyze function bodies and actor definitions
    for def in &program.definitions {
        match def {
            Definition::Function(func) => {
                if let Err(errors) = analyze_function(func, &mut symbols, &mut tracker) {
                    for err in errors {
                        error_collector.push(err);
                    }
                }
            }
            Definition::Actor(actor) => {
                symbols.enter_scope();
                symbols.current_actor = Some(actor.name.clone());
                symbols.fields = actor
                    .params
                    .iter()
                    .map(|p| p.name.clone())
                    .chain(actor.members.iter().filter_map(|m| match m {
                        ActorMember::Field(f) => Some(f.name.clone()),
                        _ => None,
                    }))
                    .collect();

                // Register actor parameters
                for param in &actor.params {
                    symbols.insert(
                        param.name.clone(),
                        Symbol::Variable(param.ty.clone(), false, true), // immutable, initialized
                    );
                }

                // Methods may call other declared methods. A field initializer can
                // read constructor parameters and fields initialized before it.
                for member in &actor.members {
                    if let ActorMember::Method(f) = member {
                        let method = symbols.methods[&(actor.name.clone(), f.name.clone())].clone();
                        symbols.insert(f.name.clone(), method);
                    }
                }
                for member in &actor.members {
                    if let ActorMember::Field(field) = member {
                        let result = validate_type(&field.ty, &symbols).and_then(|_| {
                            let actual =
                                analyze_expr(&field.init, &mut symbols, false, &mut tracker)?;
                            require(&field.ty, &actual)
                        });
                        if let Err(e) = result {
                            error_collector.push(e);
                        }
                        symbols.insert(
                            field.name.clone(),
                            Symbol::Variable(field.ty.clone(), field.is_mutable, true),
                        );
                    }
                }
                for member in &actor.members {
                    if let ActorMember::Method(f) = member {
                        if let Err(errors) = analyze_function(f, &mut symbols, &mut tracker) {
                            for err in errors {
                                error_collector.push(err);
                            }
                        }
                    }
                }

                symbols.current_actor = None;
                symbols.fields.clear();
                // Exit actor scope
                symbols.exit_scope();
            }
            _ => {}
        }
    }

    // Generate warnings from usage tracker
    let warnings = tracker.generate_warnings();
    for warning in &warnings {
        error_collector.push(warning.clone());
    }

    if error_collector.has_errors() {
        error_collector
            .to_result()
            .map(|_| (symbols, error_collector.warnings.clone()))
    } else {
        Ok((symbols, error_collector.warnings))
    }
}

fn analyze_function(
    func: &FunctionDef,
    symbols: &mut SymbolTable,
    tracker: &mut UsageTracker,
) -> Result<(), Vec<CompileError>> {
    let mut error_collector = ErrorCollector::new();

    symbols.return_type = func.return_type.clone().unwrap_or(Type::Unit);
    if symbols.return_type != Type::Unit && !always_returns(&func.body) {
        error_collector.push(CompileError::from_kind(ErrorKind::MissingReturn));
    }
    if let Err(e) = validate_type(&symbols.return_type, symbols) {
        error_collector.push(e);
    }
    // Pure actor helpers have no access to actor state. Their parameters and local
    // variables are ordinary by-value bindings.
    let mut hidden = Vec::new();
    if !func.is_io {
        for name in &symbols.fields {
            if let Some(binding) = symbols.scopes.last_mut().unwrap().remove(name) {
                hidden.push((name.clone(), binding));
            }
        }
    }
    symbols.enter_scope();
    for param in &func.params {
        if let Err(e) = validate_type(&param.ty, symbols) {
            error_collector.push(e);
        }
        if symbols.lookup_in_current_scope(&param.name).is_some() {
            error_collector.push(error(format!("Duplicate parameter {}", param.name)));
        }
        symbols.insert(
            param.name.clone(),
            Symbol::Variable(param.ty.clone(), false, true),
        );
    }

    // A failed nested statement may have opened additional lexical scopes.
    let depth = symbols.scopes.len();
    for stmt in &func.body.stmts {
        if let Err(e) = analyze_stmt(stmt, symbols, func.is_io, tracker) {
            error_collector.push(e);
            symbols.scopes.truncate(depth);
        }
    }

    symbols.exit_scope();
    for (name, value) in hidden {
        symbols.insert(name, value);
    }

    // Return all collected errors
    error_collector.to_result()
}

pub fn analyze_stmt(
    stmt: &Stmt,
    symbols: &mut SymbolTable,
    is_io_context: bool,
    tracker: &mut UsageTracker,
) -> Result<(), CompileError> {
    match &stmt.kind {
        StmtKind::Let(name, ty_opt, expr) => {
            if let Some(ty) = ty_opt {
                validate_type(ty, symbols)?;
            }
            // Check for duplicate definition in current scope
            if symbols.lookup_in_current_scope(name).is_some() {
                return Err(CompileError::from_kind(ErrorKind::DuplicateDefinition {
                    name: name.clone(),
                })
                .with_span(stmt.span));
            }

            let expr_ty = analyze_expr(expr, symbols, is_io_context, tracker)?;
            if let Some(expected_ty) = ty_opt {
                if !check_type_compatibility(expected_ty, &expr_ty) {
                    return Err(CompileError::from_kind(ErrorKind::TypeMismatch {
                        expected: format!("{:?}", expected_ty),
                        found: format!("{:?}", expr_ty),
                    })
                    .with_span(expr.span));
                }
            }
            symbols.insert(
                name.clone(),
                Symbol::Variable(
                    match ty_opt {
                        Some(ty) => ty.clone(),
                        None => known(&expr_ty).map_err(|e| e.with_span(expr.span))?,
                    },
                    false,
                    true,
                ),
            );
            // Track variable definition
            tracker.define_variable(name.clone(), stmt.span);
            // let is always initialized
        }
        StmtKind::Var(name, ty_opt, init_opt) => {
            if let Some(ty) = ty_opt {
                validate_type(ty, symbols)?;
            }
            // Check for duplicate definition in current scope
            if symbols.lookup_in_current_scope(name).is_some() {
                return Err(CompileError::from_kind(ErrorKind::DuplicateDefinition {
                    name: name.clone(),
                })
                .with_span(stmt.span));
            }

            let var_ty = match (ty_opt, init_opt) {
                // Case 1: Both type and initializer
                (Some(ty), Some(init)) => {
                    let init_ty = analyze_expr(init, symbols, is_io_context, tracker)?;
                    if !check_type_compatibility(ty, &init_ty) {
                        return Err(CompileError::from_kind(ErrorKind::TypeMismatch {
                            expected: format!("{:?}", ty),
                            found: format!("{:?}", init_ty),
                        })
                        .with_span(init.span));
                    }
                    ty.clone()
                }
                // Case 2: Only initializer (type inference)
                (None, Some(init)) => known(&analyze_expr(init, symbols, is_io_context, tracker)?)
                    .map_err(|e| e.with_span(init.span))?,
                // Case 3: Only type annotation (no initializer) - this is valid
                (Some(ty), None) => ty.clone(),
                // Case 4: Neither type nor initializer - ERROR
                (None, None) => {
                    return Err(CompileError::from_kind(ErrorKind::Other {
                        message: format!(
                            "Variable '{}' must have either a type annotation or an initializer",
                            name
                        ),
                    })
                    .with_span(stmt.span));
                }
            };

            // Var is initialized if init_opt.is_some()
            let is_initialized = init_opt.is_some();
            symbols.insert(name.clone(), Symbol::Variable(var_ty, true, is_initialized));
            // Track variable definition
            tracker.define_variable(name.clone(), stmt.span);
        }
        StmtKind::Assign(name, expr) => {
            // Check variable exists and is mutable
            let (var_ty, is_mutable) = if let Some(sym) = symbols.lookup(name) {
                match sym {
                    Symbol::Variable(var_ty, is_mutable, _) => {
                        if !*is_mutable {
                            return Err(CompileError::from_kind(ErrorKind::ImmutableAssignment {
                                name: name.clone(),
                            })
                            .with_span(stmt.span));
                        }
                        (var_ty.clone(), *is_mutable)
                    }
                    _ => {
                        return Err(CompileError::from_kind(ErrorKind::Other {
                            message: format!(
                                "'{}' is not a variable and cannot be assigned to",
                                name
                            ),
                        })
                        .with_span(stmt.span));
                    }
                }
            } else {
                return Err(CompileError::from_kind(ErrorKind::UndefinedVariable {
                    name: name.clone(),
                })
                .with_span(stmt.span));
            };

            let actual = analyze_expr(expr, symbols, is_io_context, tracker)?;
            require(&var_ty, &actual).map_err(|e| e.with_span(expr.span))?;
            // After assignment, variable is initialized
            symbols.update(name, Symbol::Variable(var_ty, is_mutable, true));
        }
        StmtKind::AssignIndex(name, index, value) => {
            let ty = match symbols.lookup(name) {
                Some(Symbol::Variable(ty, true, true)) => ty.clone(),
                _ => {
                    return Err(error(format!(
                        "Index assignment requires an initialized mutable collection: {name}"
                    )))
                }
            };
            let (key, element) = match ty {
                Type::Generic(kind, types) if kind == "List" && types.len() == 1 => {
                    (Type::Int, types[0].clone())
                }
                Type::Generic(kind, types) if kind == "Map" && types.len() == 2 => {
                    (types[0].clone(), types[1].clone())
                }
                _ => {
                    return Err(error(format!(
                        "{} does not support index assignment",
                        ty.name()
                    )))
                }
            };
            require(&key, &analyze_expr(index, symbols, is_io_context, tracker)?)?;
            require(
                &element,
                &analyze_expr(value, symbols, is_io_context, tracker)?,
            )?;
        }
        StmtKind::Expr(expr) => {
            analyze_expr(expr, symbols, is_io_context, tracker)?;
        }
        StmtKind::Return(expr) => {
            let actual = if let Some(e) = expr {
                analyze_expr(e, symbols, is_io_context, tracker)?
            } else {
                Type::Unit
            };
            require(&symbols.return_type, &actual).map_err(|e| e.with_span(stmt.span))?;
        }
        StmtKind::If(cond, then_block, else_block) => {
            require(
                &Type::Bool,
                &analyze_expr(cond, symbols, is_io_context, tracker)?,
            )?;
            // TODO: Check cond is boolean

            // Snapshot initialization state before branching
            let pre_state = symbols.get_initialization_snapshot();

            // Analyze 'then' block
            symbols.enter_scope();
            for s in &then_block.stmts {
                analyze_stmt(s, symbols, is_io_context, tracker)?;
            }
            symbols.exit_scope();

            // Capture state after 'then' block
            let then_state = symbols.get_initialization_snapshot();

            // Restore state to pre-branching for 'else' block
            symbols.restore_initialization_snapshot(&pre_state);

            // Analyze 'else' block
            let else_state = if let Some(else_block) = else_block {
                symbols.enter_scope();
                for s in &else_block.stmts {
                    analyze_stmt(s, symbols, is_io_context, tracker)?;
                }
                symbols.exit_scope();
                symbols.get_initialization_snapshot()
            } else {
                pre_state.clone() // If no else, state is same as pre-branching
            };

            // Merge states: Variable is initialized only if initialized in BOTH branches
            let mut merged_state = pre_state.clone();

            for (i, scope) in merged_state.iter_mut().enumerate() {
                for (name, init) in scope.iter_mut() {
                    // Find status in then_state
                    let then_init = if i < then_state.len() {
                        then_state[i]
                            .iter()
                            .find(|(n, _)| n == name)
                            .map(|(_, init)| *init)
                            .unwrap_or(*init)
                    } else {
                        *init
                    };

                    // Find status in else_state
                    let else_init = if i < else_state.len() {
                        else_state[i]
                            .iter()
                            .find(|(n, _)| n == name)
                            .map(|(_, init)| *init)
                            .unwrap_or(*init)
                    } else {
                        *init
                    };

                    // Intersection: initialized only if initialized in both
                    *init = then_init && else_init;
                }
            }

            symbols.restore_initialization_snapshot(&merged_state);
        }
        StmtKind::While(cond, body) => {
            require(
                &Type::Bool,
                &analyze_expr(cond, symbols, is_io_context, tracker)?,
            )?;

            let before_loop = symbols.get_initialization_snapshot();
            symbols.enter_scope();
            for s in &body.stmts {
                analyze_stmt(s, symbols, is_io_context, tracker)?;
            }
            symbols.exit_scope();
            symbols.restore_initialization_snapshot(&before_loop);
        }
        StmtKind::For(iter, start, end, body) => {
            require(
                &Type::Int,
                &analyze_expr(start, symbols, is_io_context, tracker)?,
            )?;
            require(
                &Type::Int,
                &analyze_expr(end, symbols, is_io_context, tracker)?,
            )?;

            let before_loop = symbols.get_initialization_snapshot();
            symbols.enter_scope();
            symbols.insert(iter.clone(), Symbol::Variable(Type::Int, false, true)); // Iterator is immutable int, initialized

            for s in &body.stmts {
                analyze_stmt(s, symbols, is_io_context, tracker)?;
            }
            symbols.exit_scope();
            symbols.restore_initialization_snapshot(&before_loop);
        }
        StmtKind::ForEach(iter, collection, body) => {
            let collection_ty = analyze_expr(collection, symbols, is_io_context, tracker)?;
            let item_ty = match collection_ty {
                Type::Generic(name, args) if name == "List" || name == "Set" || name == "Array" => {
                    if !args.is_empty() {
                        args[0].clone()
                    } else {
                        return Err(CompileError::from_kind(ErrorKind::Other {
                            message: "Collection must have a type argument".to_string(),
                        })
                        .with_span(stmt.span));
                    }
                }
                Type::Generic(name, _) if name == "Map" => {
                    return Err(CompileError::from_kind(ErrorKind::Other {
                        message: "Cannot iterate over Map directly. Use map.keys() or map.values()"
                            .to_string(),
                    })
                    .with_span(stmt.span));
                }
                _ => {
                    return Err(CompileError::from_kind(ErrorKind::TypeMismatch {
                        expected: "Collection (List or Set)".to_string(),
                        found: format!("{:?}", collection_ty),
                    })
                    .with_span(stmt.span));
                }
            };

            let before_loop = symbols.get_initialization_snapshot();
            symbols.enter_scope();
            symbols.insert(iter.clone(), Symbol::Variable(item_ty, false, true)); // initialized
            for s in &body.stmts {
                analyze_stmt(s, symbols, is_io_context, tracker)?;
            }
            symbols.exit_scope();
            symbols.restore_initialization_snapshot(&before_loop);
        }
    }
    Ok(())
}

fn analyze_expr(
    expr: &Expr,
    symbols: &mut SymbolTable,
    is_io_context: bool,
    tracker: &mut UsageTracker,
) -> Result<Type, CompileError> {
    match &expr.kind {
        ExprKind::Literal(lit) => match lit {
            Literal::Int(_) => Ok(Type::Int),
            Literal::Float64(_) => Ok(Type::Float64),
            Literal::String(_) => Ok(Type::String),
            Literal::Bool(_) => Ok(Type::Bool),
        },
        ExprKind::Variable(name) => {
            if let Some(sym) = symbols.lookup(name) {
                match sym {
                    Symbol::Variable(ty, _, is_initialized) => {
                        if !is_initialized {
                            return Err(CompileError::from_kind(
                                ErrorKind::UninitializedVariable { name: name.clone() },
                            )
                            .with_span(expr.span));
                        }
                        // Track variable usage
                        tracker.use_variable(name);
                        Ok(ty.clone())
                    }
                    _ => Err(CompileError::from_kind(ErrorKind::Other {
                        message: format!("'{}' is not a variable", name),
                    })
                    .with_span(expr.span)),
                }
            } else {
                let mut err =
                    CompileError::from_kind(ErrorKind::UndefinedVariable { name: name.clone() })
                        .with_span(expr.span);
                if let Some(suggestion) = find_suggestion(name, symbols) {
                    err = err.with_suggestion(format!("Did you mean '{}'?", suggestion));
                }
                Err(err)
            }
        }
        ExprKind::BinaryOp(lhs, op, rhs) => {
            let lhs_ty = analyze_expr(lhs, symbols, is_io_context, tracker)?;
            let rhs_ty = analyze_expr(rhs, symbols, is_io_context, tracker)?;

            match op {
                BinaryOp::Add if lhs_ty == Type::String || rhs_ty == Type::String => {
                    Ok(Type::String)
                }
                BinaryOp::Eq | BinaryOp::Ne => {
                    require(&lhs_ty, &rhs_ty)?;
                    Ok(Type::Bool)
                }
                _ if lhs_ty == rhs_ty && lhs_ty.numeric() => match op {
                    BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => Ok(Type::Bool),
                    _ => Ok(lhs_ty),
                },
                _ => Err(error(format!(
                    "Invalid {op:?} operands {} and {}",
                    lhs_ty.name(),
                    rhs_ty.name()
                ))
                .with_span(expr.span)),
            }
        }
        ExprKind::Index(target, index) => {
            let target = analyze_expr(target, symbols, is_io_context, tracker)?;
            let index = analyze_expr(index, symbols, is_io_context, tracker)?;
            match target {
                Type::Generic(kind, types)
                    if matches!(kind.as_str(), "Array" | "List") && types.len() == 1 =>
                {
                    require(&Type::Int, &index)?;
                    known(&types[0])
                }
                Type::Generic(kind, types) if kind == "Map" && types.len() == 2 => {
                    require(&types[0], &index)?;
                    known(&types[1])
                }
                _ => {
                    Err(error(format!("{} cannot be indexed", target.name())).with_span(expr.span))
                }
            }
        }
        ExprKind::Call(target, method, args) => {
            tracker.call_function(method);
            let types: Vec<_> = args
                .iter()
                .map(|a| analyze_expr(a, symbols, is_io_context, tracker))
                .collect::<Result<_, _>>()?;
            if let ExprKind::Variable(name) = &target.kind {
                if method == "new" && types.is_empty() {
                    match name.as_str() {
                        "List" => return Ok(Type::generic("List", vec![Type::Unknown])),
                        "MutableMap" => {
                            return Ok(Type::generic("Map", vec![Type::Unknown, Type::Unknown]))
                        }
                        "MutableSet" => return Ok(Type::generic("Set", vec![Type::Unknown])),
                        _ => {}
                    }
                }
                if name == "$scope" {
                    if crate::builtins::reserved(method) {
                        if crate::builtins::is_io(method) && !is_io_context {
                            return Err(
                                error(format!("{method} requires io fun")).with_span(expr.span)
                            );
                        }
                        if method == "task" || method == "watch" {
                            let event = if method == "task" {
                                "TaskResult"
                            } else {
                                "ActorStopped"
                            };
                            let owner = symbols.current_actor.as_ref().ok_or_else(|| {
                                error(format!("{method} requires an owning actor"))
                            })?;
                            if !symbols.routes.contains_key(&(owner.clone(), event.into())) {
                                return Err(error(format!(
                                    "Actor {owner} needs a handler for {event}"
                                )));
                            }
                        }
                        return crate::builtins::check(method, &types, symbols)
                            .map_err(|e| error(e).with_span(expr.span));
                    }
                    if let Some(Symbol::Function(params, output, io)) = symbols.lookup(method) {
                        if *io && !is_io_context {
                            return Err(
                                error(format!("{method} requires io fun")).with_span(expr.span)
                            );
                        }
                        arguments(params, &types).map_err(|e| e.with_span(expr.span))?;
                        return Ok(output.clone().unwrap_or(Type::Unit));
                    }
                    let mut e = CompileError::from_kind(ErrorKind::UnknownFunction {
                        name: method.clone(),
                    })
                    .with_span(expr.span);
                    if let Some(hint) = find_suggestion(method, symbols) {
                        e = e.with_suggestion(format!("Did you mean '{hint}'?"));
                    }
                    return Err(e);
                }
            }
            let target_ty = analyze_expr(target, symbols, is_io_context, tracker)?;
            if method == "askAsync" {
                if !is_io_context {
                    return Err(error("askAsync requires io fun"));
                }
                let mut values = vec![target_ty];
                values.extend(types);
                return crate::builtins::check(method, &values, symbols)
                    .map_err(|e| error(e).with_span(expr.span));
            }
            // Mutable collection methods operate only on a caller-owned binding.
            if let Type::Generic(kind, args) = &target_ty {
                use Type::*;
                let mut updated = args.clone();
                let mut mutation = false;
                let result = match (
                    kind.as_str(),
                    method.as_str(),
                    args.as_slice(),
                    types.as_slice(),
                ) {
                    ("List" | "Set", "add", [elem], [item]) => {
                        require(elem, item)?;
                        if *elem == Unknown {
                            updated[0] = item.clone();
                        }
                        mutation = true;
                        Some(Bool)
                    }
                    ("Map", "put", [key, elem], [k, v]) => {
                        require(key, k)?;
                        require(elem, v)?;
                        if *key == Unknown {
                            updated[0] = k.clone();
                        }
                        if *elem == Unknown {
                            updated[1] = v.clone();
                        }
                        mutation = true;
                        Some(Bool)
                    }
                    ("List", "get", [elem], [Int]) => Some(elem.clone()),
                    ("Map", "get", [key, elem], [k]) => {
                        require(key, k)?;
                        Some(elem.clone())
                    }
                    ("Set", "contains", [elem], [item])
                    | ("Map", "containsKey", [elem, _], [item]) => {
                        require(elem, item)?;
                        Some(Bool)
                    }
                    ("Map", "keys", [key, _], [])
                    | ("Map", "values", [_, key], [])
                    | ("Set", "values", [key], []) => {
                        Some(Type::generic("List", vec![key.clone()]))
                    }
                    ("Map", "entrySet", [key, elem], []) => Some(Type::generic(
                        "List",
                        vec![Type::generic("Entry", vec![key.clone(), elem.clone()])],
                    )),
                    ("Entry", "key", [key, _], []) | ("Entry", "value", [_, key], []) => {
                        Some(key.clone())
                    }
                    ("List" | "Map" | "Set", "size", _, []) => Some(Int),
                    ("List" | "Map" | "Set", "isEmpty", _, []) => Some(Bool),
                    ("Map", "remove", [key, _], [k]) | ("Set", "remove", [key], [k]) => {
                        require(key, k)?;
                        mutation = true;
                        Some(Bool)
                    }
                    ("List" | "Map" | "Set", "clear", _, []) => {
                        mutation = true;
                        Some(Bool)
                    }
                    ("List" | "Set", "addAll", _, [other]) | ("Map", "putAll", _, [other]) => {
                        require(&target_ty, other)?;
                        mutation = true;
                        Some(Bool)
                    }
                    _ => None,
                };
                if let Some(result) = result {
                    if mutation {
                        let ExprKind::Variable(name) = &target.kind else {
                            return Err(error("Mutating a collection requires a mutable binding"));
                        };
                        if !matches!(symbols.lookup(name), Some(Symbol::Variable(_, true, true))) {
                            return Err(error(format!("{name} is immutable")));
                        }
                        symbols.update(
                            name,
                            Symbol::Variable(Type::generic(kind, updated), true, true),
                        );
                    }
                    return known(&result);
                }
            }
            Err(CompileError::from_kind(ErrorKind::UnknownMethod {
                method: method.clone(),
                ty: target_ty.name(),
            })
            .with_span(expr.span))
        }
        ExprKind::Ask { target, message } | ExprKind::Send { target, message } => {
            if !is_io_context {
                return Err(error("Sending an actor request requires io fun").with_span(expr.span));
            }
            if matches!(expr.kind, ExprKind::Ask { .. })
                && matches!(&target.kind,ExprKind::Call(_,method,_) if method=="selfRef")
            {
                return Err(error("Cannot wait for a request to this actor").with_span(expr.span));
            }
            let receiver = analyze_expr(target, symbols, is_io_context, tracker)?;
            let request = analyze_expr(message, symbols, is_io_context, tracker)?;
            let reply = symbols
                .reply(&receiver, &request)
                .map_err(|e| error(e).with_span(expr.span))?;
            if matches!(expr.kind, ExprKind::Ask { .. }) {
                Ok(reply)
            } else {
                Ok(Type::Unit)
            }
        }
        ExprKind::Construct {
            name,
            args,
            field_names: _,
        } => {
            if system_event(name) {
                return Err(error(format!("{name} is a runtime event")).with_span(expr.span));
            }
            // Validate that 'name' is a registered data message
            match symbols.lookup(name) {
                Some(Symbol::DataMessage(fields)) => {
                    // Clone fields to avoid borrow checker issues
                    let fields = fields.clone();

                    // Validate argument count
                    if args.len() != fields.len() {
                        return Err(CompileError::from_kind(ErrorKind::ArgumentCountMismatch {
                            expected: fields.len(),
                            found: args.len(),
                        })
                        .with_span(expr.span));
                    }

                    // Analyze and type-check each argument
                    let mut errors = Vec::new();
                    for (i, arg) in args.iter().enumerate() {
                        match analyze_expr(arg, symbols, is_io_context, tracker) {
                            Ok(arg_type) => {
                                let expected_type = &fields[i].1;
                                if !check_type_compatibility(&arg_type, expected_type) {
                                    errors.push(
                                        CompileError::from_kind(ErrorKind::TypeMismatch {
                                            expected: format!("{:?}", expected_type),
                                            found: format!("{:?}", arg_type),
                                        })
                                        .with_span(arg.span),
                                    );
                                }
                            }
                            Err(e) => {
                                errors.push(e);
                            }
                        }
                    }

                    // If there were any errors, return them all
                    if !errors.is_empty() {
                        // For now, return the first error. A more robust system would collect all.
                        return Err(errors.remove(0));
                    }

                    // Return the constructed message type
                    Ok(Type::UserDefined(name.clone()))
                }
                Some(_) => Err(CompileError::from_kind(ErrorKind::Other {
                    message: format!("'{}' is not a data message", name),
                })
                .with_span(expr.span)),
                None => {
                    let mut err = CompileError::from_kind(ErrorKind::Other {
                        message: format!("Undefined data message '{}'", name),
                    })
                    .with_span(expr.span);
                    if let Some(suggestion) = find_suggestion(name, symbols) {
                        err = err.with_suggestion(format!("Did you mean '{}'?", suggestion));
                    }
                    Err(err)
                }
            }
        }
        ExprKind::Spawn { actor_type, args } => {
            // Validate that actor_type is a registered actor
            match symbols.lookup(actor_type) {
                Some(Symbol::Actor(_)) => {
                    if !is_io_context {
                        return Err(error("spawn requires io fun").with_span(expr.span));
                    }
                    let actual: Vec<_> = args
                        .iter()
                        .map(|a| analyze_expr(a, symbols, is_io_context, tracker))
                        .collect::<Result<_, _>>()?;
                    arguments(&symbols.constructors[actor_type], &actual)
                        .map_err(|e| e.with_span(expr.span))?;
                    // Return ActorRef<actor_type>
                    Ok(Type::ActorRef(Box::new(Type::UserDefined(
                        actor_type.clone(),
                    ))))
                }
                _ => {
                    let mut err = CompileError::from_kind(ErrorKind::Other {
                        message: format!("Unknown actor type: {}", actor_type),
                    })
                    .with_span(expr.span);
                    if let Some(suggestion) = find_suggestion(actor_type, symbols) {
                        err = err.with_suggestion(format!("Did you mean '{}'?", suggestion));
                    }
                    Err(err)
                }
            }
        }
        ExprKind::FieldAccess(expr_inner, field) => {
            let target_ty = analyze_expr(expr_inner, symbols, is_io_context, tracker)?;
            match target_ty {
                Type::UserDefined(type_name) => {
                    // Look up the type definition to find fields
                    if let Some(Symbol::DataMessage(fields)) = symbols.lookup(&type_name) {
                        for (fname, fty) in fields {
                            if fname == field {
                                return Ok(fty.clone());
                            }
                        }
                        Err(CompileError::from_kind(ErrorKind::UnknownField {
                            field: field.clone(),
                            ty: type_name,
                        })
                        .with_span(expr.span))
                    } else {
                        Err(CompileError::from_kind(ErrorKind::Other {
                            message: format!("Type '{}' does not have fields", type_name),
                        })
                        .with_span(expr.span))
                    }
                }
                _ => Err(CompileError::from_kind(ErrorKind::Other {
                    message: format!("Cannot access field '{}' on type {:?}", field, target_ty),
                })
                .with_span(expr.span)),
            }
        }
    }
}
