// xazz-compiler/src/checker.rs — static semantic analyzer (Type Checker)
//
// Walks the Program AST produced by the parser and detects semantic errors
// at compile time that could not be caught before runtime.
//
// Checks performed:
//   - references to undeclared / use-before-declaration variables, models, schemas
//   - duplicate declarations (schema / model / variable)
//   - schema-based column existence validation (SafeLoadViolation + did-you-mean)
//   - join target variable existence
//   - cast() target type validity
//   - missing aggregate after groupBy, string-column aggregate warnings
//   - train() / predict() model and variable reference validation
//
// Since AST nodes carry no spans, errors are created with span(0,0) and
// CompileError::Display omits the line in that case. Fix suggestions are
// provided automatically via ErrorKind::generate_suggestion().

use std::collections::{HashMap, HashSet};

use crate::ast::{
    AggFn, AggSpec, BinOpKind, ChartConfig, DpArgs, EmbeddingVocab, Expr, FillNullValue, JoinHow,
    LayerKind, PipelineOp, PipelineSource, Program, ScaleMethod, SplitStrategy, Stmt, StructField,
    TrainConfig,
};
use crate::error::{CompileError, ErrorKind};
use crate::ir;
use xazz_core::i18n::is_korean;

/// withDp() ε upper bound — exceeding this means privacy protection is effectively gone, so warn.
const MAX_EPSILON_WARN: f64 = 10.0;

/// Column type information (canonical name + nullable flag)
#[derive(Debug, Clone, PartialEq)]
pub struct CheckerColType {
    pub name: String,
    pub option: bool,
}

impl CheckerColType {
    fn new(name: &str, option: bool) -> Self {
        CheckerColType {
            name: name.to_string(),
            option,
        }
    }
    fn is_numeric(&self) -> bool {
        matches!(self.name.as_str(), "int" | "float")
    }
}

/// Analysis result — list of errors and warnings
#[derive(Debug, Clone, Default)]
pub struct CheckResult {
    pub errors: Vec<CompileError>,
    pub warnings: Vec<CompileError>,
}

impl CheckResult {
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }
    pub fn is_err(&self) -> bool {
        !self.errors.is_empty()
    }
}

/// Analyzer state — schema / model / variable symbol table
struct Analyzer {
    schemas: HashMap<String, Vec<StructField>>,
    models: HashMap<String, Vec<LayerKind>>,
    vars: HashMap<String, VarInfo>,
    trained_vars: HashSet<String>,
    errors: Vec<CompileError>,
    warnings: Vec<CompileError>,
    /// Typed IR (built alongside checking — prevents double inference).
    ir: ir::TypedProgram,
    /// Per-statement token slices (Some when going through check_source, for Span resolution)
    stmt_tokens: Option<Vec<Vec<crate::Token>>>,
    /// index of the statement currently being processed
    cur_stmt: usize,
}

/// Inferred column schema for a variable
#[derive(Debug, Clone, Default)]
struct VarInfo {
    columns: HashMap<String, CheckerColType>,
}

/// Mutable state accumulated during pipeline checking — shared by per-operator handlers (check_*_op).
struct PipelineCheckState {
    cols: HashMap<String, CheckerColType>,
    steps: Vec<ir::Step>,
    pending_group: Option<String>,
    yields_model: bool,
}

/// Top-level entry point of the analyzer — checks a Program AST.
pub fn check_program(program: &Program) -> CheckResult {
    let mut a = Analyzer::new(None);
    a.check_program(program);
    CheckResult {
        errors: a.errors,
        warnings: a.warnings,
    }
}

/// Checks a Program AST and builds a typed IR alongside the check.
///
/// (Prevents double inference: diagnostics and IR are built in the same single pass.)
pub fn analyze_program(program: &Program) -> (CheckResult, ir::TypedProgram) {
    let mut a = Analyzer::new(None);
    a.check_program(program);
    (
        CheckResult {
            errors: a.errors,
            warnings: a.warnings,
        },
        a.ir,
    )
}

/// Analyze a parsed source program while retaining token spans for diagnostics.
/// The tokens must correspond to the statements in `program` in source order.
pub fn analyze_program_with_tokens(
    program: &Program,
    tokens: &[crate::Token],
) -> (CheckResult, ir::TypedProgram) {
    let stmt_tokens = segment_statements(tokens, program.stmts.len());
    let mut a = Analyzer::new(Some(stmt_tokens));
    a.check_program(program);
    (
        CheckResult {
            errors: a.errors,
            warnings: a.warnings,
        },
        a.ir,
    )
}

/// Returns the result of lexing, parsing, and checking a source string.
///
/// If there is a lexer/parser error, returns (Err, empty result).
/// On success, each CheckResult diagnostic carries a line/column (Span) within the source.
pub fn check_source(source: &str) -> (crate::CompileResult<crate::Program>, CheckResult) {
    let (parsed, check) = compile_ir(source);
    (parsed.map(|(program, _ir)| program), check)
}

/// Lexes and parses a source string to produce Program + Typed IR + diagnostics together.
///
/// If there is a lexer/parser error, returns (Err, empty result).
/// On success, diagnostics carry a Span and the IR includes column-level types.
pub fn compile_ir(
    source: &str,
) -> (
    crate::CompileResult<(crate::Program, ir::TypedProgram)>,
    CheckResult,
) {
    let tokens = match crate::Lexer::new(source).tokenize() {
        Ok(t) => t,
        Err(e) => return (Err(e), CheckResult::default()),
    };
    match crate::Parser::new(tokens.clone()).parse() {
        Ok(program) => {
            let (check, ir) = analyze_program_with_tokens(&program, &tokens);
            (Ok((program, ir)), check)
        }
        Err(e) => (Err(e), CheckResult::default()),
    }
}

/// Splits a token stream into statement-sized slices.
///
/// The parser starts a statement with `type` / `v` / `mut` / `model` / `run` or
/// `Ident |> ...` (expression statement). It cuts at these boundaries and
/// returns per-statement token slices. (Count must match AST stmts.)
fn segment_statements(tokens: &[crate::Token], expected: usize) -> Vec<Vec<crate::Token>> {
    use crate::TokenKind;

    let starts_stmt = |k: &TokenKind| {
        matches!(
            k,
            TokenKind::Type
                | TokenKind::Import
                | TokenKind::V
                | TokenKind::Mut
                | TokenKind::Model
                | TokenKind::Run
        )
    };

    let mut segments: Vec<Vec<crate::Token>> = Vec::new();
    let mut current: Vec<crate::Token> = Vec::new();

    for i in 0..tokens.len() {
        let tk = &tokens[i].kind;
        // expression statement boundary: `Ident |> ...` starts a new statement
        // only when the preceding token is a terminator (`;` `}` `)`). This
        // prevents mis-segmenting an Ident that appears mid-pipeline, e.g. `v x = ... |> ...`.
        let prev_is_terminator = current
            .last()
            .map(|t| {
                matches!(
                    &t.kind,
                    TokenKind::Semicolon | TokenKind::RBrace | TokenKind::RParen
                )
            })
            .unwrap_or(false);
        let expr_boundary = matches!(tk, TokenKind::Ident(_))
            && matches!(
                tokens.get(i + 1).map(|t| &t.kind),
                Some(TokenKind::Pipeline)
            )
            && prev_is_terminator;

        if !current.is_empty() && (starts_stmt(tk) || expr_boundary) {
            segments.push(std::mem::take(&mut current));
        }
        current.push(tokens[i].clone());
    }
    if !current.is_empty() {
        segments.push(current);
    }

    // On boundary detection failure, return everything as one slice (behavior guaranteed)
    if segments.len() != expected {
        return vec![tokens.to_vec()];
    }
    segments
}

impl Analyzer {
    fn new(stmt_tokens: Option<Vec<Vec<crate::Token>>>) -> Self {
        Analyzer {
            schemas: HashMap::new(),
            models: HashMap::new(),
            vars: HashMap::new(),
            trained_vars: HashSet::new(),
            errors: Vec::new(),
            warnings: Vec::new(),
            ir: ir::TypedProgram::new(),
            stmt_tokens,
            cur_stmt: 0,
        }
    }

    fn check_program(&mut self, program: &Program) {
        for stmt in &program.stmts {
            self.check_stmt(stmt);
            self.cur_stmt += 1;
        }
    }

    fn check_stmt(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::Import { path } => {
                // Imports are resolved into the AST before analysis (modules.rs);
                // a bare import reaching the checker is a resolution failure.
                self.error(
                    ErrorKind::Other("미해석 import".to_string()),
                    Some(path),
                    if is_korean() {
                        format!(
                            "import \"{}\" 을(를) 해석하지 못했습니다. 모듈 파일을 확인하세요.",
                            path
                        )
                    } else {
                        format!(
                            "import \"{}\" was not resolved. Check that the module file exists.",
                            path
                        )
                    },
                );
            }
            Stmt::TypeDecl { name, fields } => self.check_type_decl(name, fields),
            Stmt::ModelDecl { name, layers } => self.check_model_decl(name, layers),
            Stmt::VarDecl {
                var_name,
                source,
                ops,
                ..
            } => self.check_var_decl(var_name, source, ops),
            Stmt::ExprStmt { source, ops } => {
                self.check_pipeline(None, source, ops);
            }
            Stmt::TrainStmt {
                source_var,
                model_name,
                config,
            } => self.check_train_stmt(source_var, model_name, config),
        }
    }

    fn check_type_decl(&mut self, name: &str, fields: &[StructField]) {
        if self.schemas.contains_key(name) {
            self.error(
                ErrorKind::Other("중복된 스키마 선언".to_string()),
                Some(name),
                if is_korean() {
                    format!(
                        "스키마 '{}' 가 두 번 선언되었습니다. 이름을 다르게 지정하거나 중복을 제거하세요.",
                        name
                    )
                } else {
                    format!(
                        "Schema '{}' is declared twice. Rename it or remove the duplicate.",
                        name
                    )
                },
            );
            return;
        }
        self.schemas.insert(name.to_string(), fields.to_vec());
        self.ir.types.push(ir::TypeDecl {
            name: name.to_string(),
            schema: ir_schema_from_fields(fields),
        });
    }

    fn check_model_decl(&mut self, name: &str, layers: &[LayerKind]) {
        if self.models.contains_key(name) {
            self.error(
                ErrorKind::Other("중복된 모델 선언".to_string()),
                Some(name),
                if is_korean() {
                    format!(
                        "모델 '{}' 이 두 번 선언되었습니다. 이름을 다르게 지정하세요.",
                        name
                    )
                } else {
                    format!(
                        "Model '{}' is declared twice. Choose a different name.",
                        name
                    )
                },
            );
            return;
        }
        let has_dense = layers
            .iter()
            .any(|l| matches!(l, LayerKind::Dense(n) if *n > 0));
        let has_conv = layers.iter().any(|l| {
            matches!(l, LayerKind::Conv1d { out_channels, kernel_size }
                if *out_channels > 0 && *kernel_size > 0)
        });
        if !has_dense && !has_conv {
            self.error(
                ErrorKind::Other("Dense/Conv1d 레이어 없음".to_string()),
                Some(name),
                if is_korean() {
                    format!(
                        "모델 '{}' 에 유효한 Dense 또는 Conv1d 레이어가 없습니다. 최소 하나의 Dense(units)/Conv1d(out_channels, kernel_size) 레이어가 필요합니다.",
                        name
                    )
                } else {
                    format!(
                        "Model '{}' has no valid Dense or Conv1d layer. At least one Dense(units)/Conv1d(out_channels, kernel_size) layer is required.",
                        name
                    )
                },
            );
        }
        for (i, layer) in layers.iter().enumerate() {
            match layer {
                LayerKind::Conv1d {
                    out_channels,
                    kernel_size,
                } if *out_channels == 0 || *kernel_size == 0 => {
                    self.error(
                        ErrorKind::Other("Conv1d 파라미터 오류".to_string()),
                        Some(name),
                        if is_korean() {
                            format!(
                                "모델 '{}' 의 Conv1d(out_channels, kernel_size) 는 둘 다 1 이상이어야 합니다.",
                                name
                            )
                        } else {
                            format!(
                                "Model '{}': Conv1d(out_channels, kernel_size) requires both values >= 1.",
                                name
                            )
                        },
                    );
                }
                LayerKind::Embedding { vocab, embed_dim } => {
                    if !vocab.is_valid() || *embed_dim == 0 {
                        self.error(
                            ErrorKind::Other("Embedding 파라미터 오류".to_string()),
                            Some(name),
                            if is_korean() {
                                format!(
                                    "모델 '{}' 의 Embedding(vocab, embed_dim) 는 vocab/embed_dim 이 모두 1 이상이어야 합니다 (컬럼별 목록은 비어 있을 수 없음).",
                                    name
                                )
                            } else {
                                format!(
                                    "Model '{}': Embedding(vocab, embed_dim) requires every vocab and embed_dim >= 1 (a per-column list cannot be empty).",
                                    name
                                )
                            },
                        );
                    }
                    if i != 0 {
                        self.error(
                            ErrorKind::Other("Embedding 레이어 위치 오류".to_string()),
                            Some(name),
                            if is_korean() {
                                format!(
                                    "모델 '{}' 의 Embedding 레이어는 입력을 범주 인덱스로 받으므로 첫 번째 레이어여야 합니다.",
                                    name
                                )
                            } else {
                                format!(
                                    "Model '{}': an Embedding layer must be the first layer (it consumes categorical indices).",
                                    name
                                )
                            },
                        );
                    }
                }
                _ => {}
            }
        }
        if layers.iter().any(|l| matches!(l, LayerKind::BatchNorm)) {
            self.warning(Some(name), if is_korean() {
                format!(
                    "모델 '{}' 에 BatchNorm() 이 포함되어 있지만 1D MLP 에서는 지원하지 않아 무시됩니다.",
                    name
                )
            } else {
                format!(
                    "Model '{}' contains BatchNorm(), which is not supported for 1D MLP and will be ignored.",
                    name
                )
            });
        }
        self.models.insert(name.to_string(), layers.to_vec());
        self.ir.models.push(ir::ModelGraph {
            name: name.to_string(),
            layers: layers.to_vec(),
        });
    }

    fn check_var_decl(&mut self, var_name: &str, source: &PipelineSource, ops: &[PipelineOp]) {
        if self.vars.contains_key(var_name) || self.trained_vars.contains(var_name) {
            self.error(
                ErrorKind::Other("중복된 변수 선언".to_string()),
                Some(var_name),
                if is_korean() {
                    format!(
                        "변수 '{}' 가 이미 선언되어 있습니다. 이름을 다르게 지정하세요.",
                        var_name
                    )
                } else {
                    format!(
                        "Variable '{}' is already declared. Choose a different name.",
                        var_name
                    )
                },
            );
            return;
        }
        let is_trained = self.check_pipeline(Some(var_name), source, ops);
        if is_trained {
            self.trained_vars.insert(var_name.to_string());
        }
    }

    /// Validates the list-valued sweep axes of a `train()` config (D3).
    ///
    /// Emits a compile error for out-of-range values (`epochs`/`batch_size` < 1,
    /// `lr` <= 0 or non-finite). A `metric:`/`sort:`/`tiebreak:`/`top:` option
    /// without a sweep grid is a no-op (there is a single combination), so it
    /// warns instead of failing. Fully non-sweep configs with no such options are
    /// a no-op.
    fn validate_train_sweep(&mut self, model_name: &str, config: &TrainConfig) {
        if config.time_column.is_some() && config.split_strategy != SplitStrategy::Sequential {
            self.error(
                ErrorKind::Other("incompatible validation split".into()),
                Some(model_name),
                "time_column requires split: sequential; random/stratified can leak future rows",
            );
        }
        // Issue #162: split strategy / time column only take effect with a
        // validation split; warn instead of silently ignoring them.
        if config.validation_split.is_none()
            && (config.split_strategy != SplitStrategy::Sequential || config.time_column.is_some())
        {
            self.warning(
                Some(model_name),
                if is_korean() {
                    format!(
                        "train({model_name}): validation_split 이 없어 split/time_column 옵션이 무시됩니다."
                    )
                } else {
                    format!(
                        "train({model_name}): split/time_column is ignored without validation_split."
                    )
                },
            );
        }
        if !config.is_sweep() {
            let mut ignored: Vec<&str> = Vec::new();
            if config.sweep_metric_explicit && !config.sweep_metric.is_classification() {
                ignored.push("metric:");
            }
            if config.sweep_sort_explicit {
                ignored.push("sort:");
            }
            if !config.sweep_tiebreak.is_empty() {
                ignored.push("tiebreak:");
            }
            if config.sweep_top.is_some() {
                ignored.push("top:");
            }
            if !ignored.is_empty() {
                let option = ignored.join("/");
                self.warning(
                    Some(model_name),
                    if is_korean() {
                        format!(
                            "train({model_name}) : 스윕 그리드(리스트형 epochs/lr/batch_size)가 없어 {option} 옵션이 무시됩니다."
                        )
                    } else {
                        format!(
                            "train({model_name}): {option} is ignored because there is no sweep grid (list-valued epochs/lr/batch_size)."
                        )
                    },
                );
            }
            return;
        }
        for &epochs in &config.sweep.epochs {
            if epochs == 0 {
                self.error(
                    ErrorKind::Other("잘못된 하이퍼파라미터".to_string()),
                    Some(model_name),
                    if is_korean() {
                        format!("train({model_name}) 스윕: epochs 값은 1 이상이어야 합니다.")
                    } else {
                        format!("train({model_name}) sweep: epochs values must be >= 1.")
                    },
                );
            }
        }
        for &lr in &config.sweep.learning_rate {
            if !(lr.is_finite() && lr > 0.0) {
                self.error(
                    ErrorKind::Other("잘못된 하이퍼파라미터".to_string()),
                    Some(model_name),
                    if is_korean() {
                        format!(
                            "train({model_name}) 스윕: lr 값은 0보다 큰 유한한 수여야 합니다. 실제: {lr}"
                        )
                    } else {
                        format!(
                            "train({model_name}) sweep: lr values must be finite and > 0. Got: {lr}"
                        )
                    },
                );
            }
        }
        for &bs in &config.sweep.batch_size {
            if bs == 0 {
                self.error(
                    ErrorKind::Other("잘못된 하이퍼파라미터".to_string()),
                    Some(model_name),
                    if is_korean() {
                        format!("train({model_name}) 스윕: batch_size 값은 1 이상이어야 합니다.")
                    } else {
                        format!("train({model_name}) sweep: batch_size values must be >= 1.")
                    },
                );
            }
        }
    }

    fn check_train_stmt(&mut self, source_var: &str, model_name: &str, config: &TrainConfig) {
        self.validate_train_sweep(model_name, config);
        if !self.vars.contains_key(source_var) {
            self.error(
                ErrorKind::UndeclaredVariable(source_var.to_string()),
                Some(source_var),
                if is_korean() {
                    format!(
                        "run {} : 데이터 소스 변수 '{}' 가 선언되지 않았습니다.",
                        source_var, source_var
                    )
                } else {
                    format!(
                        "run {} : data source variable '{}' is not declared.",
                        source_var, source_var
                    )
                },
            );
            return;
        }
        if !self.models.contains_key(model_name) {
            self.error(
                ErrorKind::Other("미선언 모델".to_string()),
                Some(model_name),
                if is_korean() {
                    format!(
                        "run |> train({}) : 모델 '{}' 이 선언되지 않았습니다. 먼저 `model {} {{ ... }}` 로 선언하세요.",
                        model_name, model_name, model_name
                    )
                } else {
                    format!(
                        "run |> train({}) : model '{}' is not declared. Declare it first with `model {} {{ ... }}`.",
                        model_name, model_name, model_name
                    )
                },
            );
            return;
        }
        if let Some(var) = self.vars.get(source_var) {
            if !var.columns.contains_key(&config.target) {
                self.error(
                    ErrorKind::SafeLoadViolation {
                        col: config.target.clone(),
                        schema: source_var.to_string(),
                        available: sorted_keys(&var.columns),
                    },
                    Some(&config.target),
                    if is_korean() {
                        format!(
                            "run |> train({}) : 타겟 컬럼 '{}' 이 소스 변수 '{}' 의 스키마에 없습니다.",
                            model_name, config.target, source_var
                        )
                    } else {
                        format!(
                            "run |> train({}) : target column '{}' is not in the schema of source variable '{}'.",
                            model_name, config.target, source_var
                        )
                    },
                );
            } else if let Some(t) = var.columns.get(&config.target)
                && !t.is_numeric()
            {
                self.warning(Some(&config.target), if is_korean() {
                    format!(
                        "타겟 컬럼 '{}' 이 숫자형이 아니어서 학습 입력이 될 수 없습니다. 학습은 숫자형 타겟을 요구합니다.",
                        config.target
                    )
                } else {
                    format!(
                        "Target column '{}' is not numeric, so it cannot be a training target. Training requires a numeric target.",
                        config.target
                    )
                });
            }
        }

        // Output-dimension guard (see `warn_model_output_dim`).
        let cols = self.vars.get(source_var).map(|v| v.columns.clone());
        if let Some(cols) = cols {
            self.warn_model_output_dim(model_name, config, &cols);
            self.validate_embedding_vocab(model_name, config, &cols);
        }

        // TrainStmt is `run <var> |> train(...)` — recorded in the IR as a model-training node with no binding.
        let input_schema = self
            .vars
            .get(source_var)
            .map(|v| ir_schema_from_map(&v.columns));
        self.ir.pipelines.push(ir::PipelineNode {
            id: self.ir.pipelines.len(),
            name: None,
            source: ir::Source::Ref {
                var: source_var.to_string(),
            },
            input_schema: input_schema.clone(),
            output_schema: input_schema.unwrap_or_default(),
            steps: vec![ir::Step::ML(ir::MLOp::Train {
                model: model_name.to_string(),
                config: config.clone(),
            })],
            yields_model: false,
        });
    }

    /// Checks a pipeline and infers the final column schema.
    /// Return value: whether the pipeline ends with train() and becomes a model variable.
    fn check_pipeline(
        &mut self,
        binding: Option<&str>,
        source: &PipelineSource,
        ops: &[PipelineOp],
    ) -> bool {
        let (input_cols, ir_source) = self.resolve_pipeline_source(source);
        let input_schema = input_cols.as_ref().map(ir_schema_from_map);
        let mut st = PipelineCheckState {
            cols: input_cols.unwrap_or_default(),
            steps: Vec::new(),
            pending_group: None,
            yields_model: false,
        };

        for op in ops {
            if self.check_op(op, &mut st) {
                break;
            }
        }

        if let Some(g) = st.pending_group.take() {
            self.error(
                ErrorKind::Other("groupBy 후 집계 누락".to_string()),
                Some(&g),
                if is_korean() {
                    format!(
                        "groupBy(\"{}\") 뒤에 sum/mean/min/max/count 등 집계 연산이 없습니다. 파이프라인이 그룹된 상태로 종료될 수 없습니다.",
                        g
                    )
                } else {
                    format!(
                        "groupBy(\"{}\") is missing an aggregate (sum/mean/min/max/count) after it. A pipeline cannot end while still grouped.",
                        g
                    )
                },
            );
        }

        let node = ir::PipelineNode {
            id: self.ir.pipelines.len(),
            name: binding.map(|s| s.to_string()),
            source: ir_source,
            input_schema,
            output_schema: ir_schema_from_map(&st.cols),
            steps: st.steps,
            yields_model: st.yields_model,
        };
        self.ir.pipelines.push(node);

        if let Some(binding) = binding {
            self.vars
                .insert(binding.to_string(), VarInfo { columns: st.cols });
        }
        st.yields_model
    }

    /// Statically analyzes a pipeline source and converts it to an IR Source.
    fn resolve_pipeline_source(
        &mut self,
        source: &PipelineSource,
    ) -> (Option<HashMap<String, CheckerColType>>, ir::Source) {
        match source {
            PipelineSource::Load {
                file_path,
                schema_name,
                options,
            } => {
                let schema_ir = self
                    .schemas
                    .get(schema_name)
                    .map(|f| ir_schema_from_fields(f));
                let columns = match self.schemas.get(schema_name) {
                    Some(fields) => {
                        let mut map = HashMap::new();
                        for f in fields {
                            map.insert(f.name.clone(), col_type_of_field(&f.field_type));
                        }
                        Some(map)
                    }
                    None => {
                        self.error(
                            ErrorKind::UndeclaredType(schema_name.to_string()),
                            Some(schema_name),
                            if is_korean() {
                                format!(
                                    "load(...) :: {} : 스키마 '{}' 이(가) 선언되지 않았습니다. `type {} = {{ ... }}` 로 먼저 선언하세요.",
                                    schema_name, schema_name, schema_name
                                )
                            } else {
                                format!(
                                    "load(...) :: {} : schema '{}' is not declared. Declare it first with `type {} = {{ ... }}`.",
                                    schema_name, schema_name, schema_name
                                )
                            },
                        );
                        None
                    }
                };
                (
                    columns,
                    ir::Source::Load {
                        file_path: file_path.clone(),
                        schema: schema_ir,
                        options: options.clone(),
                    },
                )
            }
            PipelineSource::VarRef(name) => {
                if self.trained_vars.contains(name) {
                    self.error(
                        ErrorKind::UndeclaredVariable(name.to_string()),
                        Some(name),
                        if is_korean() {
                            format!(
                                "변수 '{}' 은 학습된 모델입니다. DataFrame 파이프라인 소스로 사용할 수 없습니다.",
                                name
                            )
                        } else {
                            format!(
                                "Variable '{}' is a trained model and cannot be used as a DataFrame pipeline source.",
                                name
                            )
                        },
                    );
                } else if let Some(var) = self.vars.get(name) {
                    return (
                        Some(var.columns.clone()),
                        ir::Source::Ref { var: name.clone() },
                    );
                } else {
                    self.error(
                        ErrorKind::UndeclaredVariable(name.to_string()),
                        Some(name),
                        if is_korean() {
                            format!(
                                "변수 '{}' 이(가) 선언되지 않았습니다. 이 변수를 이전 파이프라인에서 먼저 선언하세요.",
                                name
                            )
                        } else {
                            format!(
                                "Variable '{}' is not declared. Declare it in an earlier pipeline first.",
                                name
                            )
                        },
                    );
                }
                (None, ir::Source::Ref { var: name.clone() })
            }
        }
    }

    /// Checks a single operator and accumulates an IR Step. Returns true to halt the pipeline (train).
    fn check_op(&mut self, op: &PipelineOp, st: &mut PipelineCheckState) -> bool {
        match op {
            PipelineOp::Train { model_name, config } => self.check_train_op(model_name, config, st),
            PipelineOp::Predict { model_var, as_col } => {
                self.check_predict_op(model_var, as_col, st)
            }
            PipelineOp::Filter(expr) => self.check_filter_op(expr, st),
            PipelineOp::Select(cols) => self.check_select_op(cols, st),
            PipelineOp::GroupBy(group_col) => self.check_groupby_op(group_col, st),
            PipelineOp::Count(Some(c)) => self.check_count_op(c, st),
            PipelineOp::Sum(_)
            | PipelineOp::Mean(_)
            | PipelineOp::Min(_)
            | PipelineOp::Max(_)
            | PipelineOp::Median(_)
            | PipelineOp::Variance(_)
            | PipelineOp::Std(_)
            | PipelineOp::Skew(_)
            | PipelineOp::Kurtosis(_) => self.check_aggregate_op(op, st),
            PipelineOp::Quantile { col, q } => self.check_quantile_op(col, *q, st),
            PipelineOp::Corr { a, b } => self.check_corr_op(a, b, st),
            PipelineOp::Histogram { col, bins } => self.check_histogram_op(col, *bins, st),
            PipelineOp::OutlierIqr { col, factor } => self.check_outlier_iqr_op(col, *factor, st),
            PipelineOp::Scale {
                col,
                method,
                as_col,
            } => self.check_scale_op(col, *method, as_col.as_deref(), st),
            PipelineOp::Agg(specs) => self.check_agg_list_op(specs, st),
            PipelineOp::Count(None) => self.check_count_all_op(st),
            PipelineOp::OrderBy { col, desc } => self.check_orderby_op(col, *desc, st),
            PipelineOp::Take(n) => self.check_take_op(*n, st),
            PipelineOp::Sample { n, seed } => self.check_sample_op(*n, *seed, st),
            PipelineOp::DropNull(drop_col) => self.check_dropnull_op(drop_col, st),
            PipelineOp::FillNull { col, value } => self.check_fillnull_op(col, value, st),
            PipelineOp::Join {
                other,
                left_on,
                right_on,
                how,
            } => self.check_join_op(other, left_on, right_on, how, st),
            PipelineOp::WithColumn { name, expr } => self.check_withcolumn_op(name, expr, st),
            PipelineOp::Chart(config) => self.check_chart_op(config, st),
            PipelineOp::Cast { col, to_type } => self.check_cast_op(col, to_type, st),
            PipelineOp::Rename { old_name, new_name } => {
                self.check_rename_op(old_name, new_name, st)
            }
            PipelineOp::Replace { col, from, to } => self.check_replace_op(col, from, to, st),
            PipelineOp::WithDp(args) => self.check_withdp_op(args, st),
            PipelineOp::Save { path, format } => self.check_save_op(path, format, st),
        }
    }

    /// Warns for unsupported output shapes. A scalar output is regression;
    /// a final Dense(k > 1) declares classification logits, whose integer labels
    /// and exact class count are checked after loading the training data.
    fn warn_model_output_dim(
        &mut self,
        model_name: &str,
        config: &TrainConfig,
        cols: &HashMap<String, CheckerColType>,
    ) {
        if !cols
            .get(&config.target)
            .is_some_and(CheckerColType::is_numeric)
        {
            return;
        }
        let input_dim = cols
            .iter()
            .filter(|(name, ty)| name.as_str() != config.target && ty.is_numeric())
            .count();
        let dim = match self.models.get(model_name) {
            Some(layers) => model_output_dim(layers, input_dim),
            None => return,
        };
        if !self
            .models
            .get(model_name)
            .is_some_and(|layers| model_output_dim_mismatch(layers, input_dim))
        {
            return;
        }
        self.warning(Some(model_name), if is_korean() {
            format!(
                "train({}) : 모델 '{}' 의 출력 차원이 {} 입니다. 타겟 '{}' 은 스칼라 하나이므로 학습이 타겟을 브로드캐스트하고 predict() 가 실패합니다. 마지막에 Dense(1) 을 추가하세요.",
                model_name, model_name, dim, config.target
            )
        } else {
            format!(
                "train({}) : model '{}' outputs {} values, but target '{}' is a single scalar; training will broadcast the target and predict() will fail. Add a final Dense(1).",
                model_name, model_name, dim, config.target
            )
        });
    }

    /// Errors when a leading `Embedding` layer declares a per-column vocab list
    /// whose length does not match the input feature count.
    ///
    /// The runtime (`EmbeddingVocab::expand`) and the emitted Rust both reject
    /// this, so catching it here fails fast. A single-element list such as
    /// `Embedding([v], d)` on a multi-column model is a likely typo for the
    /// shared form `Embedding(v, d)`; flagging it avoids a late runtime error.
    fn validate_embedding_vocab(
        &mut self,
        model_name: &str,
        config: &TrainConfig,
        cols: &HashMap<String, CheckerColType>,
    ) {
        if !cols
            .get(&config.target)
            .is_some_and(CheckerColType::is_numeric)
        {
            return;
        }
        let feature_count = cols
            .iter()
            .filter(|(name, ty)| name.as_str() != config.target && ty.is_numeric())
            .count();
        let vocab_len = match self
            .models
            .get(model_name)
            .and_then(|layers| layers.first())
        {
            Some(LayerKind::Embedding {
                vocab: EmbeddingVocab::PerColumn(vs),
                ..
            }) => vs.len(),
            _ => return,
        };
        if vocab_len == feature_count {
            return;
        }
        self.error(
            ErrorKind::Other("Embedding 컬럼별 vocab 길이 오류".to_string()),
            Some(model_name),
            if is_korean() {
                format!(
                    "train({}) : 모델 '{}' 의 Embedding 컬럼별 vocab {}개가 입력 특성 컬럼 수 {}개와 다릅니다. 목록 길이를 맞추거나 공유 형식 `Embedding(vocab, embed_dim)` 을 사용하세요.",
                    model_name, model_name, vocab_len, feature_count
                )
            } else {
                format!(
                    "train({}) : model '{}' declares {} per-column vocab entr{} but the input has {} feature column(s). Match the list length or use the shared form `Embedding(vocab, embed_dim)`.",
                    model_name,
                    model_name,
                    vocab_len,
                    if vocab_len == 1 { "y" } else { "ies" },
                    feature_count
                )
            },
        );
    }

    fn check_train_op(
        &mut self,
        model_name: &String,
        config: &TrainConfig,
        st: &mut PipelineCheckState,
    ) -> bool {
        self.validate_train_sweep(model_name, config);
        if !self.models.contains_key(model_name) {
            self.error(
                ErrorKind::Other("미선언 모델".to_string()),
                Some(model_name),
                if is_korean() {
                    format!(
                        "train({}) : 모델 '{}' 은(는) 선언되지 않았습니다. 먼저 `model {} {{ ... }}` 로 선언하세요.",
                        model_name, model_name, model_name
                    )
                } else {
                    format!(
                        "train({}) : model '{}' is not declared. Declare it first with `model {} {{ ... }}`.",
                        model_name, model_name, model_name
                    )
                },
            );
        }
        self.warn_model_output_dim(model_name, config, &st.cols);
        self.validate_embedding_vocab(model_name, config, &st.cols);
        st.steps.push(ir::Step::ML(ir::MLOp::Train {
            model: model_name.clone(),
            config: config.clone(),
        }));
        st.yields_model = true;
        true
    }

    fn check_predict_op(
        &mut self,
        model_var: &String,
        as_col: &Option<String>,
        st: &mut PipelineCheckState,
    ) -> bool {
        if !self.trained_vars.contains(model_var) && !self.models.contains_key(model_var) {
            self.error(
                ErrorKind::UndeclaredVariable(model_var.to_string()),
                Some(model_var),
                if is_korean() {
                    format!(
                        "predict({}) : 변수 '{}' 은(는) 학습된 모델도 선언된 모델도 아닙니다. `v {} = ... |> train(...)` 으로 학습하거나 `model {} {{ ... }}` 로 선언하세요.",
                        model_var, model_var, model_var, model_var
                    )
                } else {
                    format!(
                        "predict({}) : '{}' is neither a trained variable nor a declared model. Train it with `v {} = ... |> train(...)` or declare `model {} {{ ... }}`.",
                        model_var, model_var, model_var, model_var
                    )
                },
            );
        }
        if let Some(name) = as_col {
            st.cols
                .insert(name.clone(), CheckerColType::new("float", true));
        }
        st.steps.push(ir::Step::ML(ir::MLOp::Predict {
            model: model_var.clone(),
            as_col: as_col.clone(),
        }));
        false
    }

    fn check_filter_op(&mut self, expr: &Expr, st: &mut PipelineCheckState) -> bool {
        self.check_expr_columns(expr, &st.cols);
        let typed = type_expr(expr, &st.cols);
        st.steps.push(ir::Step::Data(ir::DataOp::Filter(typed)));
        false
    }

    fn check_select_op(&mut self, cols_sel: &Vec<String>, st: &mut PipelineCheckState) -> bool {
        let mut next = HashMap::new();
        for c in cols_sel {
            if let Some(t) = st.cols.get(c) {
                next.insert(c.clone(), t.clone());
            } else {
                self.column_missing_with_available(c, "select", &st.cols);
            }
        }
        st.cols = next;
        st.steps
            .push(ir::Step::Data(ir::DataOp::Select(cols_sel.clone())));
        false
    }

    fn check_groupby_op(&mut self, group_col: &str, st: &mut PipelineCheckState) -> bool {
        self.check_column(group_col, "groupBy", &st.cols);
        st.pending_group = Some(group_col.to_owned());
        st.steps
            .push(ir::Step::Data(ir::DataOp::GroupBy(group_col.to_owned())));
        false
    }

    // count(col) counts rows and is unrelated to column type — only check existence
    fn check_count_op(&mut self, c: &str, st: &mut PipelineCheckState) -> bool {
        self.check_column(c, "count", &st.cols);
        st.pending_group = None;
        st.steps.push(ir::Step::Data(ir::DataOp::Aggregate {
            kind: ir::AggKind::Count,
            col: c.to_owned(),
        }));
        false
    }

    fn check_aggregate_op(&mut self, op: &PipelineOp, st: &mut PipelineCheckState) -> bool {
        let (kind, agg_col) = aggregate_kind_col(op);
        self.check_agg_column(&agg_col, &st.cols);
        st.pending_group = None;
        st.steps
            .push(ir::Step::Data(ir::DataOp::Aggregate { kind, col: agg_col }));
        false
    }

    fn check_quantile_op(&mut self, col: &str, q: f64, st: &mut PipelineCheckState) -> bool {
        self.check_agg_column(col, &st.cols);
        st.pending_group = None;
        st.steps.push(ir::Step::Data(ir::DataOp::Quantile {
            col: col.to_owned(),
            q,
        }));
        false
    }

    fn check_corr_op(&mut self, a: &str, b: &str, st: &mut PipelineCheckState) -> bool {
        self.check_agg_column(a, &st.cols);
        self.check_agg_column(b, &st.cols);
        st.pending_group = None;
        st.steps.push(ir::Step::Data(ir::DataOp::Corr {
            a: a.to_owned(),
            b: b.to_owned(),
        }));
        false
    }

    /// `histogram("col", bins: N)` replaces the frame with `(bin, n)` rows, so
    /// the tracked schema is swapped for those two derived columns.
    fn check_histogram_op(&mut self, col: &str, bins: usize, st: &mut PipelineCheckState) -> bool {
        self.check_agg_column(col, &st.cols);
        st.pending_group = None;
        let mut next = HashMap::new();
        next.insert("bin".to_owned(), CheckerColType::new("str", false));
        next.insert("n".to_owned(), CheckerColType::new("int", false));
        st.cols = next;
        st.steps.push(ir::Step::Data(ir::DataOp::Histogram {
            col: col.to_owned(),
            bins,
        }));
        false
    }

    /// `outlierIqr("col", factor: f)` filters rows; the column set is unchanged.
    fn check_outlier_iqr_op(
        &mut self,
        col: &str,
        factor: f64,
        st: &mut PipelineCheckState,
    ) -> bool {
        self.check_agg_column(col, &st.cols);
        st.steps.push(ir::Step::Data(ir::DataOp::OutlierIqr {
            col: col.to_owned(),
            factor,
        }));
        false
    }

    /// `scale("col", method: ...)` rescales the column. Without `as` the column is
    /// replaced in place (column set unchanged); with `as: "new"` a new float column
    /// is added and the original is kept. It is a row-wise transform, so
    /// `pending_group` is left untouched.
    fn check_scale_op(
        &mut self,
        col: &str,
        method: ScaleMethod,
        as_col: Option<&str>,
        st: &mut PipelineCheckState,
    ) -> bool {
        self.check_agg_column(col, &st.cols);
        if let Some(name) = as_col {
            st.cols
                .insert(name.to_owned(), ir_col_type_to_checker(&ir::ColType::Float));
        }
        st.steps.push(ir::Step::Data(ir::DataOp::Scale {
            col: col.to_owned(),
            method,
            as_col: as_col.map(str::to_owned),
        }));
        false
    }

    fn check_agg_list_op(&mut self, specs: &[AggSpec], st: &mut PipelineCheckState) -> bool {
        let mut lowered = Vec::with_capacity(specs.len());
        for spec in specs {
            self.check_agg_column(&spec.col, &st.cols);
            lowered.push((agg_kind_from_fn(spec.func), spec.col.clone()));
        }
        st.pending_group = None;
        st.steps.push(ir::Step::Data(ir::DataOp::AggList(lowered)));
        false
    }

    fn check_count_all_op(&mut self, st: &mut PipelineCheckState) -> bool {
        st.pending_group = None;
        st.steps.push(ir::Step::Data(ir::DataOp::Aggregate {
            kind: ir::AggKind::Len,
            col: String::new(),
        }));
        false
    }

    fn check_orderby_op(&mut self, col: &str, desc: bool, st: &mut PipelineCheckState) -> bool {
        self.check_column(col, "orderBy", &st.cols);
        st.steps.push(ir::Step::Data(ir::DataOp::Sort {
            col: col.to_owned(),
            desc,
        }));
        false
    }

    fn check_take_op(&mut self, n: i64, st: &mut PipelineCheckState) -> bool {
        st.steps.push(ir::Step::Data(ir::DataOp::Limit(n)));
        false
    }

    fn check_sample_op(&mut self, n: i64, seed: Option<i64>, st: &mut PipelineCheckState) -> bool {
        st.steps
            .push(ir::Step::Data(ir::DataOp::Sample { n, seed }));
        false
    }

    fn check_dropnull_op(&mut self, drop_col: &str, st: &mut PipelineCheckState) -> bool {
        self.check_column(drop_col, "dropNull", &st.cols);
        st.steps
            .push(ir::Step::Data(ir::DataOp::DropNull(drop_col.to_owned())));
        false
    }

    fn check_fillnull_op(
        &mut self,
        col: &String,
        value: &FillNullValue,
        st: &mut PipelineCheckState,
    ) -> bool {
        self.check_column(col, "fillNull", &st.cols);
        if let Some(t) = st.cols.get(col)
            && !t.option
            && t.name != "unknown"
        {
            self.error(
                    ErrorKind::Other("fillNull on non-nullable column".to_string()),
                    Some(col),
                    if is_korean() {
                        format!(
                            "fillNull(\"{}\", ...) : 컬럼 '{}' 은 null을 허용하지 않는 타입으로 선언되어 있습니다. 스키마에서 '{}' 을(를) Option<{}> 으로 선언하거나, 이 연산을 제거하세요.",
                            col, col, col, t.name
                        )
                    } else {
                        format!(
                            "fillNull(\"{}\", ...) : column '{}' is declared as a non-nullable type. Declare '{}' as Option<{}> in the schema, or remove this operation.",
                            col, col, col, t.name
                        )
                    },
                );
        }
        self.check_fill_value(col, value, &st.cols);
        st.steps.push(ir::Step::Data(ir::DataOp::FillNull {
            col: col.clone(),
            value: fill_value_ir(value),
        }));
        false
    }

    fn check_join_op(
        &mut self,
        other: &String,
        left_on: &Vec<String>,
        right_on: &Vec<String>,
        how: &JoinHow,
        st: &mut PipelineCheckState,
    ) -> bool {
        for k in left_on {
            self.check_column(k, "join(left_on)", &st.cols);
        }
        if self.trained_vars.contains(other) {
            self.error(
                ErrorKind::UndeclaredVariable(other.to_string()),
                Some(other),
                if is_korean() {
                    format!("join() 대상 변수 '{}' 은 학습된 모델입니다.", other)
                } else {
                    format!("join() target variable '{}' is a trained model.", other)
                },
            );
        } else if let Some(var) = self.vars.get(other) {
            let right_cols: HashMap<String, CheckerColType> = var.columns.clone();
            for k in right_on {
                self.check_column(k, "join(right_on)", &right_cols);
            }
        } else {
            self.error(
                ErrorKind::UndeclaredVariable(other.to_string()),
                Some(other),
                if is_korean() {
                    format!("join() 대상 변수 '{}' 이(가) 선언되지 않았습니다.", other)
                } else {
                    format!("join() target variable '{}' is not declared.", other)
                },
            );
        }
        st.steps.push(ir::Step::Data(ir::DataOp::Join {
            other: other.clone(),
            left_on: left_on.clone(),
            right_on: right_on.clone(),
            how: how.clone(),
        }));
        false
    }

    fn check_withcolumn_op(
        &mut self,
        name: &str,
        expr: &Expr,
        st: &mut PipelineCheckState,
    ) -> bool {
        self.check_expr_columns(expr, &st.cols);
        self.check_division_by_zero(expr);
        let typed = type_expr(expr, &st.cols);
        st.cols
            .insert(name.to_owned(), ir_col_type_to_checker(&typed.ty));
        st.steps.push(ir::Step::Data(ir::DataOp::WithColumn {
            name: name.to_owned(),
            expr: typed,
        }));
        false
    }

    fn check_chart_op(&mut self, config: &ChartConfig, st: &mut PipelineCheckState) -> bool {
        self.check_chart(config, &st.cols);
        st.steps
            .push(ir::Step::Side(ir::SideOp::Chart(config.clone())));
        false
    }

    fn check_cast_op(&mut self, col: &str, to_type: &str, st: &mut PipelineCheckState) -> bool {
        if !matches!(to_type, "float" | "int" | "str" | "bool") {
            self.error(
                ErrorKind::Other("알 수 없는 cast 타입".to_string()),
                Some(to_type),
                if is_korean() {
                    format!(
                        "cast(\"{}\", \"{}\") : 알 수 없는 타입 '{}'. 지원 타입: \"float\", \"int\", \"str\", \"bool\"",
                        col, to_type, to_type
                    )
                } else {
                    format!(
                        "cast(\"{}\", \"{}\") : unknown type '{}'. Supported types: \"float\", \"int\", \"str\", \"bool\"",
                        col, to_type, to_type
                    )
                },
            );
        }
        self.check_column(col, "cast", &st.cols);
        if let Some(t) = st.cols.get(col).cloned() {
            let nt = normalize_type(to_type);
            st.cols
                .insert(col.to_owned(), CheckerColType::new(nt, t.option));
        }
        st.steps.push(ir::Step::Data(ir::DataOp::Cast {
            col: col.to_owned(),
            to: to_type.to_owned(),
        }));
        false
    }

    fn check_rename_op(
        &mut self,
        old_name: &str,
        new_name: &str,
        st: &mut PipelineCheckState,
    ) -> bool {
        self.check_column(old_name, "rename", &st.cols);
        if let Some(t) = st.cols.remove(old_name) {
            st.cols.insert(new_name.to_owned(), t);
        }
        st.steps.push(ir::Step::Data(ir::DataOp::Rename {
            old: old_name.to_owned(),
            new: new_name.to_owned(),
        }));
        false
    }

    fn check_replace_op(
        &mut self,
        col: &str,
        from: &str,
        to: &str,
        st: &mut PipelineCheckState,
    ) -> bool {
        self.check_column(col, "replace", &st.cols);
        st.steps.push(ir::Step::Data(ir::DataOp::Replace {
            col: col.to_owned(),
            from: from.to_owned(),
            to: to.to_owned(),
        }));
        false
    }

    // ── v0.6 withDp — argument ranges validated by the parser, numeric column existence by runtime ──
    fn check_withdp_op(&mut self, args: &DpArgs, st: &mut PipelineCheckState) -> bool {
        // after noise injection, numeric columns are promoted to float
        for t in st.cols.values_mut() {
            if t.is_numeric() {
                *t = CheckerColType::new("float", t.option);
            }
        }
        if args.epsilon > MAX_EPSILON_WARN {
            self.warning(None, if is_korean() {
                format!(
                    "withDp(epsilon: {}) : ε 이 10을 초과하면 프라이버시 보호 효과가 사실상 없습니다. 1.0 이하 권장.",
                    args.epsilon
                )
            } else {
                format!(
                    "withDp(epsilon: {}) : ε above 10 provides effectively no privacy protection. 1.0 or less is recommended.",
                    args.epsilon
                )
            });
        }
        st.steps
            .push(ir::Step::Side(ir::SideOp::WithDp(args.clone())));
        false
    }

    // ── save() — output artifact write (issue #52) ─────────────────────────
    // A save() step does not change the pipeline's held columns; it only
    // materializes the current DataFrame to a file. Schema flows unchanged.
    fn check_save_op(
        &mut self,
        path: &str,
        format: &crate::ast::SaveFormat,
        st: &mut PipelineCheckState,
    ) -> bool {
        st.steps.push(ir::Step::Side(ir::SideOp::Save {
            path: path.to_owned(),
            format: *format,
        }));
        false
    }

    fn check_agg_column(&mut self, col: &str, cols: &HashMap<String, CheckerColType>) {
        match cols.get(col) {
            Some(t) if !t.is_numeric() => {
                self.warning(Some(col), if is_korean() {
                    format!(
                        "집계 컬럼 '{}' 이 숫자형이 아닙니다. 집계(sum/mean/min/max)는 숫자형 컬럼에만 의미가 있습니다.",
                        col
                    )
                } else {
                    format!(
                        "Aggregate column '{}' is not numeric. Aggregates (sum/mean/min/max) only make sense on numeric columns.",
                        col
                    )
                });
            }
            None => {
                self.column_missing_with_available(
                    col,
                    if is_korean() { "집계" } else { "aggregate" },
                    cols,
                );
            }
            _ => {}
        }
    }

    fn check_fill_value(
        &mut self,
        col: &str,
        value: &FillNullValue,
        cols: &HashMap<String, CheckerColType>,
    ) {
        if let Some(t) = cols.get(col) {
            // `mode`/`ffill` preserve the column type, so they never warn here.
            let is_str_fill = matches!(value, FillNullValue::Str(_));
            let is_numeric_fill = matches!(
                value,
                FillNullValue::Int(_)
                    | FillNullValue::Float(_)
                    | FillNullValue::Zero
                    | FillNullValue::Mean
                    | FillNullValue::Median
            );
            if is_str_fill && t.is_numeric() {
                self.warning(Some(col), if is_korean() {
                    format!(
                        "fillNull(\"{}\", <문자열>) : 숫자형 컬럼 '{}' 을 문자열로 채우면 타입이 바뀔 수 있습니다.",
                        col, col
                    )
                } else {
                    format!(
                        "fillNull(\"{}\", <string>) : filling numeric column '{}' with a string may change its type.",
                        col, col
                    )
                });
            } else if is_numeric_fill && !t.is_numeric() && t.name != "unknown" {
                self.warning(Some(col), if is_korean() {
                    format!(
                        "fillNull(\"{}\", <숫자>) : 문자열 컬럼 '{}' 에 숫자 값을 채우면 타입이 바뀔 수 있습니다.",
                        col, col
                    )
                } else {
                    format!(
                        "fillNull(\"{}\", <number>) : filling string column '{}' with a number may change its type.",
                        col, col
                    )
                });
            }
        }
    }

    fn check_chart(&mut self, config: &ChartConfig, cols: &HashMap<String, CheckerColType>) {
        let checks: [Option<&str>; 2] = match config.chart_type.as_str() {
            "pie" => [config.label.as_deref(), config.value.as_deref()],
            _ => [config.x.as_deref(), config.y.as_deref()],
        };
        for c in checks.iter().flatten() {
            self.check_column(c, "chart", cols);
        }
    }

    fn check_expr_columns(&mut self, expr: &Expr, cols: &HashMap<String, CheckerColType>) {
        match expr {
            Expr::Ident(c) => {
                self.check_column(
                    c,
                    if is_korean() {
                        "표현식"
                    } else {
                        "expression"
                    },
                    cols,
                );
            }
            Expr::BinOp { lhs, rhs, .. } => {
                self.check_expr_columns(lhs, cols);
                self.check_expr_columns(rhs, cols);
            }
            _ => {}
        }
    }

    /// Statically detects when a Div operand's denominator is literal 0 and emits a warning.
    /// (Data-dependent "0 exists in column" can only be determined at runtime, so
    ///  only literal-0 denominators determinable at compile time are handled here.)
    fn check_division_by_zero(&mut self, expr: &Expr) {
        if let Expr::BinOp { lhs, op, rhs } = expr {
            if *op == BinOpKind::Div && is_zero_literal(rhs.as_ref()) {
                let message = if is_korean() {
                    "리터럴 0 으로 나누기 감지 (컴파일 타임) — DivisionByZero. 분모가 데이터에 따라 0 이 될 수 있는 경우 filter/치환으로 처리하세요."
                } else {
                    "Division by a literal zero detected (compile-time) — DivisionByZero. If the denominator can become 0 in data, handle it with a filter or replacement."
                };
                let span = self.resolve_span(None);
                self.warnings.push(CompileError::new(
                    ErrorKind::DivisionByZero {
                        col: "(literal)".to_string(),
                        row_count: 0,
                        expr_context: format_expr_display(expr),
                    },
                    span,
                    message,
                ));
            }
            self.check_division_by_zero(lhs);
            self.check_division_by_zero(rhs);
        }
    }

    fn check_column(&mut self, col: &str, ctx: &str, cols: &HashMap<String, CheckerColType>) {
        if !cols.contains_key(col) {
            self.column_missing_with_available(col, ctx, cols);
        }
    }

    /// Emits an error with a did-you-mean hint when a column existence check fails.
    /// `cols` are the current pipeline's schema columns (fallback to other variables' columns if empty).
    fn column_missing_with_available(
        &mut self,
        col: &str,
        ctx: &str,
        cols: &HashMap<String, CheckerColType>,
    ) {
        let mut available: Vec<String> = cols.keys().cloned().collect();
        if available.is_empty() {
            available = self
                .vars
                .values()
                .flat_map(|v| v.columns.keys().cloned())
                .collect();
        }
        available.sort();
        available.dedup();
        self.error(
            ErrorKind::SafeLoadViolation {
                col: col.to_string(),
                schema: ctx.to_string(),
                available,
            },
            Some(col),
            if is_korean() {
                format!("{}: 스키마에 '{}' 컬럼이 존재하지 않습니다.", ctx, col)
            } else {
                format!("{}: column '{}' does not exist in the schema.", ctx, col)
            },
        );
    }

    fn error(&mut self, kind: ErrorKind, anchor: Option<&str>, message: impl Into<String>) {
        let message = message.into();
        let span = self.resolve_span(anchor);
        self.errors.push(CompileError::new(kind, span, message));
    }

    fn warning(&mut self, anchor: Option<&str>, message: impl Into<String>) {
        let message = message.into();
        let span = self.resolve_span(anchor);
        self.warnings.push(CompileError::new(
            ErrorKind::Other("경고".to_string()),
            span,
            message,
        ));
    }

    /// Finds and returns the Span of `anchor` (identifier/keyword name) in the current statement's tokens.
    ///
    /// - If anchor is None or there are no statement tokens, fall back to the first statement token's Span.
    /// - If there is no first statement token either (internal/runtime path), returns Span(0,0).
    fn resolve_span(&self, anchor: Option<&str>) -> crate::Span {
        use crate::TokenKind;

        let Some(stmts) = &self.stmt_tokens else {
            return crate::Span::new(0, 0);
        };
        let Some(tokens) = stmts.get(self.cur_stmt) else {
            return crate::Span::new(0, 0);
        };

        // match anchor identifier token (Ident or reserved keyword)
        let matched = anchor.and_then(|name| {
            tokens.iter().find(|t| match &t.kind {
                TokenKind::Ident(n) => n == name,
                other => format!("{:?}", other).to_lowercase() == name.to_lowercase(),
            })
        });

        match matched {
            Some(t) => t.span.clone(),
            None => tokens
                .first()
                .map(|t| t.span.clone())
                .unwrap_or_else(|| crate::Span::new(0, 0)),
        }
    }
}

/// Checks whether a literal is 0 (for DivisionByZero static checking).
fn is_zero_literal(expr: &Expr) -> bool {
    match expr {
        Expr::IntLit(0) => true,
        Expr::FloatLit(f) => *f == 0.0,
        _ => false,
    }
}

/// Converts an expression to a human-readable string (DivisionByZero warning context).
fn format_expr_display(expr: &Expr) -> String {
    match expr {
        Expr::Ident(s) => format!("col(\"{}\")", s),
        Expr::StringLit(s) => format!("\"{}\"", s),
        Expr::IntLit(n) => n.to_string(),
        Expr::FloatLit(f) => f.to_string(),
        Expr::BoolLit(b) => b.to_string(),
        Expr::BinOp { lhs, op, rhs } => {
            let op_str = match op {
                BinOpKind::Add => "+",
                BinOpKind::Sub => "-",
                BinOpKind::Mul => "*",
                BinOpKind::Div => "/",
                BinOpKind::Eq => "==",
                BinOpKind::NotEq => "!=",
                BinOpKind::Lt => "<",
                BinOpKind::Gt => ">",
                BinOpKind::LtEq => "<=",
                BinOpKind::GtEq => ">=",
            };
            format!(
                "{} {} {}",
                format_expr_display(lhs),
                op_str,
                format_expr_display(rhs)
            )
        }
    }
}

/// Converts a schema field_type string → CheckerColType (supports Option<T>)
fn col_type_of_field(field_type: &str) -> CheckerColType {
    if let Some(inner) = field_type.strip_prefix("Option<") {
        CheckerColType::new(normalize_type(inner.trim_end_matches('>')), true)
    } else {
        CheckerColType::new(normalize_type(field_type), false)
    }
}

fn normalize_type(t: &str) -> &'static str {
    match t {
        "string" | "str" => "string",
        "int" => "int",
        "float" => "float",
        "bool" => "bool",
        _ => "unknown",
    }
}

/// Infers an expression's result type and builds a typed IR expression.
/// (used by withColumn / filter, etc. — single inference point.)
fn type_expr(expr: &Expr, cols: &HashMap<String, CheckerColType>) -> ir::TypedExpr {
    match expr {
        Expr::Ident(c) => {
            let ty = cols
                .get(c)
                .map(to_ir_col_type)
                .unwrap_or(ir::ColType::Nullable(Box::new(ir::ColType::Unknown)));
            ir::TypedExpr::new(ir::TypedExprKind::Column(c.clone()), ty)
        }
        Expr::IntLit(n) => ir::TypedExpr::new(ir::TypedExprKind::Int(*n), ir::ColType::Int),
        Expr::FloatLit(f) => ir::TypedExpr::new(ir::TypedExprKind::Float(*f), ir::ColType::Float),
        Expr::BoolLit(b) => ir::TypedExpr::new(ir::TypedExprKind::Bool(*b), ir::ColType::Bool),
        Expr::StringLit(s) => {
            ir::TypedExpr::new(ir::TypedExprKind::Str(s.clone()), ir::ColType::String)
        }
        Expr::BinOp { lhs, op, rhs } => {
            let l = type_expr(lhs, cols);
            let r = type_expr(rhs, cols);
            let ty = match op {
                BinOpKind::Eq
                | BinOpKind::NotEq
                | BinOpKind::Lt
                | BinOpKind::Gt
                | BinOpKind::LtEq
                | BinOpKind::GtEq => ir::ColType::Bool,
                BinOpKind::Add | BinOpKind::Sub | BinOpKind::Mul | BinOpKind::Div => {
                    ir::ColType::Float
                }
            };
            ir::TypedExpr::new(
                ir::TypedExprKind::BinOp {
                    op: op.clone(),
                    lhs: Box::new(l),
                    rhs: Box::new(r),
                },
                ty,
            )
        }
    }
}

/// Converts a checker-local CheckerColType → IR ColType.
fn to_ir_col_type(ct: &CheckerColType) -> ir::ColType {
    let base = match ct.name.as_str() {
        "string" => ir::ColType::String,
        "int" => ir::ColType::Int,
        "float" => ir::ColType::Float,
        "bool" => ir::ColType::Bool,
        _ => ir::ColType::Unknown,
    };
    if ct.option {
        ir::ColType::Nullable(Box::new(base))
    } else {
        base
    }
}

/// Converts an IR ColType → checker-local CheckerColType.
fn ir_col_type_to_checker(ty: &ir::ColType) -> CheckerColType {
    match ty {
        ir::ColType::Nullable(inner) => CheckerColType::new(inner.name(), true),
        other => CheckerColType::new(other.name(), false),
    }
}

/// Converts an AST StructField list → IR Schema (for type declarations).
fn ir_schema_from_fields(fields: &[StructField]) -> ir::Schema {
    ir::Schema::new(
        fields
            .iter()
            .map(|f| {
                ir::SchemaField::new(
                    f.name.clone(),
                    to_ir_col_type(&col_type_of_field(&f.field_type)),
                )
            })
            .collect(),
    )
}

/// Converts a checker column map → IR Schema (for pipeline I/O, deterministic by name sorting).
fn ir_schema_from_map(cols: &HashMap<String, CheckerColType>) -> ir::Schema {
    let mut fields: Vec<ir::SchemaField> = cols
        .iter()
        .map(|(k, v)| ir::SchemaField::new(k.clone(), to_ir_col_type(v)))
        .collect();
    fields.sort_by(|a, b| a.name.cmp(&b.name));
    ir::Schema::new(fields)
}

/// Converts a fillNull fill value → IR FillValue.
fn fill_value_ir(value: &FillNullValue) -> ir::FillValue {
    match value {
        FillNullValue::Int(n) => ir::FillValue::Int(*n),
        FillNullValue::Float(f) => ir::FillValue::Float(*f),
        FillNullValue::Str(s) => ir::FillValue::Str(s.clone()),
        FillNullValue::Mean => ir::FillValue::Mean,
        FillNullValue::Median => ir::FillValue::Median,
        FillNullValue::Mode => ir::FillValue::Mode,
        FillNullValue::Ffill => ir::FillValue::Ffill,
        FillNullValue::Zero => ir::FillValue::Zero,
    }
}

/// Maps an AST aggregate function to its IR kind.
fn agg_kind_from_fn(func: AggFn) -> ir::AggKind {
    match func {
        AggFn::Sum => ir::AggKind::Sum,
        AggFn::Mean => ir::AggKind::Mean,
        AggFn::Min => ir::AggKind::Min,
        AggFn::Max => ir::AggKind::Max,
        AggFn::Count => ir::AggKind::Count,
        AggFn::Median => ir::AggKind::Median,
        AggFn::Variance => ir::AggKind::Variance,
        AggFn::Std => ir::AggKind::Std,
        AggFn::Skew => ir::AggKind::Skew,
        AggFn::Kurtosis => ir::AggKind::Kurtosis,
    }
}

/// Extracts an aggregate operator → (AggKind, column name).
fn aggregate_kind_col(op: &PipelineOp) -> (ir::AggKind, String) {
    match op {
        PipelineOp::Sum(c) => (ir::AggKind::Sum, c.clone()),
        PipelineOp::Mean(c) => (ir::AggKind::Mean, c.clone()),
        PipelineOp::Min(c) => (ir::AggKind::Min, c.clone()),
        PipelineOp::Max(c) => (ir::AggKind::Max, c.clone()),
        PipelineOp::Median(c) => (ir::AggKind::Median, c.clone()),
        PipelineOp::Variance(c) => (ir::AggKind::Variance, c.clone()),
        PipelineOp::Std(c) => (ir::AggKind::Std, c.clone()),
        PipelineOp::Skew(c) => (ir::AggKind::Skew, c.clone()),
        PipelineOp::Kurtosis(c) => (ir::AggKind::Kurtosis, c.clone()),
        _ => unreachable!("집계 연산자만 전달"),
    }
}

fn sorted_keys(map: &HashMap<String, CheckerColType>) -> Vec<String> {
    let mut keys: Vec<String> = map.keys().cloned().collect();
    keys.sort();
    keys
}

/// Computes a model's final output dimension for a given numeric feature count.
///
/// Mirrors the runtime graph builder (`xazz-exec::dl::build_mlp`): Dense replaces
/// the width, while Conv1d/Embedding flatten their output by multiplying. Used to
/// catch models whose output is not the single scalar a regression target needs.
pub fn model_output_dim(layers: &[LayerKind], input_dim: usize) -> usize {
    let mut cur = input_dim;
    for layer in layers {
        match layer {
            LayerKind::Dense(n) if *n > 0 => cur = *n,
            LayerKind::Conv1d { out_channels, .. } if *out_channels > 0 => cur *= *out_channels,
            LayerKind::Embedding { embed_dim, .. } if *embed_dim > 0 => cur *= *embed_dim,
            _ => {}
        }
    }
    cur
}

/// Whether a scalar regression target would be broadcast by this model chain.
///
/// True when the final output dimension is not 1, except for a classification head
/// `Dense(k > 1)` whose logits are decoded at runtime. This is the `input_dim`-aware
/// counterpart of the emitter's structural "last layer is not `Dense(1)`" check: a
/// chain ending in `Conv1d(1, ..)` with a single feature is scalar and must not warn.
pub fn model_output_dim_mismatch(layers: &[LayerKind], input_dim: usize) -> bool {
    model_output_dim(layers, input_dim) != 1
        && !matches!(layers.last(), Some(LayerKind::Dense(width)) if *width > 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Lexer;
    use crate::parser::Parser;
    use xazz_core::i18n::{Lang, reset_lang, set_lang};

    fn check(src: &str) -> CheckResult {
        let tokens = Lexer::new(src).tokenize().unwrap();
        let program = Parser::new(tokens).parse().unwrap();
        check_program(&program)
    }

    fn err_kinds(result: &CheckResult) -> Vec<String> {
        result
            .errors
            .iter()
            .map(|e| format!("{:?}", e.kind))
            .collect()
    }

    /// Language-agnostic check for the "option ignored without a sweep grid" warning.
    fn is_ignored_warning(message: &str) -> bool {
        message.contains("ignored") || message.contains("무시")
    }

    #[test]
    fn ok_pipeline_no_diagnostics() {
        let r = check(
            "type S = { station: string, pm10: Option<float> };
             v a = load(\"x.csv\") :: S |> filter(pm10 > 10) |> mean(\"pm10\");",
        );
        assert!(r.is_ok(), "예상치 못한 오류: {:?}", r.errors);
        assert!(r.warnings.is_empty());
    }

    #[test]
    fn undeclared_schema_is_error() {
        let r = check("v a = load(\"x.csv\") :: Missing |> select([a]);");
        assert!(r.is_err());
        assert!(err_kinds(&r).iter().any(|k| k.contains("UndeclaredType")));
    }

    // ── issue #164: statistical operators ────────────────────────────────────

    #[test]
    fn statistical_operators_check_ok() {
        let r = check(
            "type X = { a: float, b: float };
             v s = load(\"x.csv\") :: X
               |> skew(\"a\")
               |> save(\"s.csv\");",
        );
        assert!(r.is_ok(), "skew 오류: {:?}", r.errors);

        let r = check(
            "type X = { a: float, b: float };
             v s = load(\"x.csv\") :: X |> corr(\"a\", \"b\") |> save(\"s.csv\");",
        );
        assert!(r.is_ok(), "corr 오류: {:?}", r.errors);

        let r = check(
            "type X = { a: float, b: float };
             v s = load(\"x.csv\") :: X |> quantile(\"a\", 0.5) |> save(\"s.csv\");",
        );
        assert!(r.is_ok(), "quantile 오류: {:?}", r.errors);

        let r = check(
            "type X = { a: float, b: float };
             v s = load(\"x.csv\") :: X |> outlierIqr(\"a\", factor: 1.5) |> select([a]) |> save(\"s.csv\");",
        );
        assert!(r.is_ok(), "outlierIqr 오류: {:?}", r.errors);
    }

    #[test]
    fn histogram_replaces_schema_with_bin_and_count() {
        let r = check(
            "type X = { a: float };
             v s = load(\"x.csv\") :: X |> histogram(\"a\", bins: 4) |> select([bin, n]) |> save(\"s.csv\");",
        );
        assert!(r.is_ok(), "histogram bin/n 오류: {:?}", r.errors);

        // The original column is gone after binning.
        let r = check(
            "type X = { a: float };
             v s = load(\"x.csv\") :: X |> histogram(\"a\", bins: 4) |> select([a]) |> save(\"s.csv\");",
        );
        assert!(r.is_err(), "histogram 이후 원본 컬럼 참조는 오류여야 함");
    }

    #[test]
    fn statistical_operator_on_missing_column_is_error() {
        let r = check(
            "type X = { a: float };
             v s = load(\"x.csv\") :: X |> skew(\"missing\") |> save(\"s.csv\");",
        );
        assert!(r.is_err(), "없는 컬럼 집계는 오류여야 함");
    }

    #[test]
    fn scale_operator_check_ok_and_missing_column() {
        let r = check(
            "type X = { a: float, b: float };
             v s = load(\"x.csv\") :: X
               |> scale(\"a\")
               |> scale(\"b\", method: \"minmax\")
               |> select([a, b])
               |> save(\"s.csv\");",
        );
        assert!(r.is_ok(), "scale 오류: {:?}", r.errors);

        let r = check(
            "type X = { a: float };
             v s = load(\"x.csv\") :: X |> scale(\"missing\") |> save(\"s.csv\");",
        );
        assert!(r.is_err(), "없는 컬럼 scale 은 오류여야 함");
    }

    #[test]
    fn scale_as_adds_referenceable_column() {
        // `as:` keeps the original column and exposes the new float column
        // to downstream operators.
        let r = check(
            "type X = { a: float };
             v s = load(\"x.csv\") :: X
               |> scale(\"a\", as: \"a_scaled\")
               |> select([a, a_scaled])
               |> save(\"s.csv\");",
        );
        assert!(r.is_ok(), "scale as: 오류: {:?}", r.errors);
    }

    #[test]
    fn undeclared_variable_ref_is_error() {
        let r = check("v a = b |> select([x]);");
        assert!(r.is_err());
        assert!(
            err_kinds(&r)
                .iter()
                .any(|k| k.contains("UndeclaredVariable"))
        );
    }

    #[test]
    fn missing_column_is_safe_load_violation() {
        let r = check(
            "type X = { station: string, pm10: float };
             v a = load(\"x.csv\") :: X |> filter(pm25 > 1);",
        );
        assert!(r.is_err());
        assert!(
            err_kinds(&r)
                .iter()
                .any(|k| k.contains("SafeLoadViolation"))
        );
    }

    #[test]
    fn missing_column_gets_did_you_mean_hint() {
        let r = check(
            "type X = { pm10: float, pm25: float };
             v a = load(\"x.csv\") :: X |> select([pm10, pm_20]);",
        );
        assert!(r.is_err());
        assert!(r.errors.iter().any(|e| e.ai_suggestion.is_some()));
    }

    #[test]
    fn duplicate_schema_is_error() {
        let r = check(
            "type X = { a: string };
             type X = { b: int };",
        );
        assert!(r.is_err());
        assert!(err_kinds(&r).iter().any(|k| k.contains("중복된 스키마")));
    }

    #[test]
    fn duplicate_var_is_error() {
        let r = check(
            "type X = { a: string };
             v p = load(\"x.csv\") :: X;
             v p = load(\"x.csv\") :: X;",
        );
        assert!(r.is_err());
        assert!(err_kinds(&r).iter().any(|k| k.contains("중복된 변수")));
    }

    #[test]
    fn join_undeclared_other_is_error() {
        let r = check(
            "type X = { a: string, id: int };
             v left = load(\"x.csv\") :: X;
             v right = left |> join(nope, left_on: [\"id\"], right_on: [\"id\"], how: \"inner\");",
        );
        assert!(r.is_err());
        assert!(
            err_kinds(&r)
                .iter()
                .any(|k| k.contains("UndeclaredVariable"))
        );
    }

    #[test]
    fn invalid_cast_type_is_error() {
        let r = check(
            "type X = { a: string };
             v p = load(\"x.csv\") :: X |> cast(\"a\", \"decimal\");",
        );
        assert!(r.is_err());
        assert!(err_kinds(&r).iter().any(|k| k.contains("알 수 없는 cast")));
    }

    #[test]
    fn group_by_without_aggregation_is_error() {
        let r = check(
            "type X = { g: string, val: float };
             v p = load(\"x.csv\") :: X |> groupBy(\"g\");",
        );
        assert!(r.is_err());
        assert!(err_kinds(&r).iter().any(|k| k.contains("groupBy 후 집계")));
    }

    #[test]
    fn train_missing_model_is_error() {
        let r = check(
            "type X = { val: float };
             v p = load(\"x.csv\") :: X |> train(Nope, target: \"val\", epochs: 10);",
        );
        assert!(r.is_err());
        assert!(err_kinds(&r).iter().any(|k| k.contains("미선언 모델")));
    }

    #[test]
    fn predict_non_model_var_is_error() {
        let r = check(
            "type X = { val: float };
             v data = load(\"x.csv\") :: X;
             v out = data |> predict(not_a_model);",
        );
        assert!(r.is_err());
        assert!(
            err_kinds(&r)
                .iter()
                .any(|k| k.contains("UndeclaredVariable"))
        );
    }

    /// #165: `predict(<Model>)` may reference a declared model name without a
    /// `train` in the same program — the runtime loads its checkpoint.
    #[test]
    fn predict_on_declared_model_without_train_is_ok() {
        let (check, ir) = analyze(
            "type X = { val: float };
             model M { Dense(1) }
             v data = load(\"x.csv\") :: X;
             v out = data |> predict(M, as: \"pred\");",
        );
        assert!(check.is_ok(), "오류: {:?}", check.errors);
        assert!(
            ir.pipelines.iter().any(|p| p.steps.iter().any(|s| matches!(
                s,
                ir::Step::ML(ir::MLOp::Predict { model, .. }) if model == "M"
            ))),
            "predict(M) 가 IR 로 내려가지 않음: {ir:?}"
        );
    }

    #[test]
    fn aggregation_on_string_warns() {
        set_lang(Lang::Ko);
        let r = check(
            "type X = { station: string, pm10: float };
             v p = load(\"x.csv\") :: X |> groupBy(\"station\") |> sum(\"station\");",
        );
        reset_lang();
        assert!(r.is_ok());
        assert!(
            r.warnings.iter().any(|w| w.message.contains("숫자형")),
            "문자열 집계 경고 없음: {:?}",
            r.warnings
        );
    }

    // ── v0.23 agg([...]) multi-aggregation ─────────────────────────────────────
    #[test]
    fn agg_list_lowers_to_agglist_step() {
        let (check, ir) = analyze(
            "type X = { g: string, val: float };
             v p = load(\"x.csv\") :: X
               |> groupBy(\"g\")
               |> agg([min(\"val\"), mean(\"val\"), max(\"val\")]);",
        );
        assert!(check.is_ok(), "오류: {:?}", check.errors);
        let p = &ir.pipelines[0];
        assert_eq!(p.steps[0], ir::Step::Data(ir::DataOp::GroupBy("g".into())));
        assert_eq!(
            p.steps[1],
            ir::Step::Data(ir::DataOp::AggList(vec![
                (ir::AggKind::Min, "val".into()),
                (ir::AggKind::Mean, "val".into()),
                (ir::AggKind::Max, "val".into()),
            ]))
        );
    }

    #[test]
    fn agg_list_satisfies_group_by_aggregation_requirement() {
        // A groupBy followed by agg([...]) must not raise the "groupBy 후 집계" error.
        let r = check(
            "type X = { g: string, val: float };
             v p = load(\"x.csv\") :: X |> groupBy(\"g\") |> agg([count(\"val\")]);",
        );
        assert!(r.is_ok(), "오류: {:?}", r.errors);
    }

    #[test]
    fn agg_list_missing_column_is_error() {
        let r = check(
            "type X = { g: string, val: float };
             v p = load(\"x.csv\") :: X |> groupBy(\"g\") |> agg([mean(\"nope\")]);",
        );
        assert!(r.is_err());
        assert!(
            err_kinds(&r)
                .iter()
                .any(|k| k.contains("SafeLoadViolation")),
            "누락 컬럼 진단: {:?}",
            err_kinds(&r)
        );
    }

    #[test]
    fn agg_list_on_string_warns() {
        set_lang(Lang::Ko);
        let r = check(
            "type X = { g: string, val: float };
             v p = load(\"x.csv\") :: X |> groupBy(\"g\") |> agg([min(\"g\"), mean(\"val\")]);",
        );
        reset_lang();
        assert!(r.is_ok(), "오류: {:?}", r.errors);
        assert!(
            r.warnings.iter().any(|w| w.message.contains("숫자형")),
            "문자열 집계 경고 없음: {:?}",
            r.warnings
        );
    }

    #[test]
    fn valid_train_and_predict_no_error() {
        let r = check(
            "type X = { a: float, b: float, y: float };
             model M { Dense(8) -> ReLU() -> Dense(1) }
             v data = load(\"x.csv\") :: X;
             v trained = data |> train(M, target: \"y\", epochs: 5);
             v pred = data |> predict(trained, as: \"pred\");",
        );
        assert!(r.is_ok(), "오류: {:?}", r.errors);
    }

    #[test]
    fn time_column_rejects_shuffled_and_stratified_splits() {
        for split in ["random", "stratified"] {
            let r = check(&format!(
                "type X = {{ t: float, y: float }}; model M {{ Dense(1) }}
                 v data = load(\"x.csv\") :: X;
                 v trained = data |> train(M, target: \"y\", validation_split: 0.5,
                     split: \"{split}\", time_column: \"t\");"
            ));
            assert!(
                r.errors
                    .iter()
                    .any(|e| e.message.contains("time_column requires"))
            );
        }
    }

    // ── D3 hyperparameter sweep validation ─────────────────────────────────────
    #[test]
    fn classification_logits_and_metric_do_not_emit_regression_warnings() {
        let r = check(
            "type S = { x: float, y: float }; model M { Dense(2) }
            v data = load(\"x.csv\") :: S;
            v trained = data |> train(M, target: \"y\", metric: \"f1\");",
        );
        assert!(r.is_ok(), "{:?}", r.errors);
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    }

    #[test]
    fn valid_train_sweep_no_error() {
        let r = check(
            "type X = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: X;
             v trained = data |> train(M, target: \"y\", epochs: [5, 10], lr: [0.01, 0.001]);",
        );
        assert!(r.is_ok(), "오류: {:?}", r.errors);
    }

    #[test]
    fn train_sweep_zero_epochs_is_error() {
        let r = check(
            "type X = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: X;
             v trained = data |> train(M, target: \"y\", epochs: [0, 10]);",
        );
        assert!(r.is_err());
        assert!(
            err_kinds(&r)
                .iter()
                .any(|k| k.contains("잘못된 하이퍼파라미터")),
            "스윕 오류 진단 없음: {:?}",
            err_kinds(&r)
        );
    }

    #[test]
    fn train_sweep_nonpositive_lr_is_error() {
        let r = check(
            "type X = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: X;
             v trained = data |> train(M, target: \"y\", lr: [0.01, 0.0]);",
        );
        assert!(r.is_err());
        assert!(
            err_kinds(&r)
                .iter()
                .any(|k| k.contains("잘못된 하이퍼파라미터")),
            "스윕 lr 오류 진단 없음: {:?}",
            err_kinds(&r)
        );
    }

    #[test]
    fn train_sort_and_top_with_sweep_no_warning() {
        let r = check(
            "type X = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: X;
             v trained = data |> train(M, target: \"y\", epochs: [5, 10], sort: \"lr\", top: 2);",
        );
        assert!(r.is_ok(), "오류: {:?}", r.errors);
        assert!(
            !r.warnings.iter().any(|w| is_ignored_warning(&w.message)),
            "스윕에서는 무시 경고가 없어야 함: {:?}",
            r.warnings.iter().map(|w| &w.message).collect::<Vec<_>>()
        );
    }

    /// Explicitly writing a default-valued option (`metric: "mse"`) is still an
    /// explicit mention and must warn when there is no sweep grid.
    #[test]
    fn train_explicit_default_metric_without_sweep_warns() {
        let r = check(
            "type X = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: X;
             v trained = data |> train(M, target: \"y\", epochs: 5, metric: \"mse\");",
        );
        assert!(r.is_ok(), "오류: {:?}", r.errors);
        assert!(
            r.warnings
                .iter()
                .any(|w| w.message.contains("metric") && is_ignored_warning(&w.message)),
            "metric 무시 경고 없음: {:?}",
            r.warnings.iter().map(|w| &w.message).collect::<Vec<_>>()
        );
    }

    /// Explicitly writing the default `sort: "metric"` must also warn without a grid.
    #[test]
    fn train_explicit_default_sort_without_sweep_warns() {
        let r = check(
            "type X = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: X;
             v trained = data |> train(M, target: \"y\", epochs: 5, sort: \"metric\");",
        );
        assert!(r.is_ok(), "오류: {:?}", r.errors);
        assert!(
            r.warnings
                .iter()
                .any(|w| w.message.contains("sort") && is_ignored_warning(&w.message)),
            "sort 무시 경고 없음: {:?}",
            r.warnings.iter().map(|w| &w.message).collect::<Vec<_>>()
        );
    }

    #[test]
    fn trained_model_var_not_usable_as_source() {
        let r = check(
            "type X = { a: float, y: float };
             model M { Dense(4) }
             v data = load(\"x.csv\") :: X;
             v m = data |> train(M, target: \"y\");
             v bad = m |> select([a]);",
        );
        assert!(r.is_err());
        assert!(
            err_kinds(&r)
                .iter()
                .any(|k| k.contains("UndeclaredVariable"))
        );
    }

    #[test]
    fn model_decl_requires_dense() {
        let r = check("model M { ReLU() -> ReLU() }");
        assert!(r.is_err());
        assert!(
            err_kinds(&r)
                .iter()
                .any(|k| k.contains("Dense/Conv1d 레이어"))
        );
    }

    #[test]
    fn conv1d_model_is_valid() {
        let r = check(
            "type X = { a: float, b: float, y: float };
             model CNN { Conv1d(4, 3) -> ReLU() -> Dense(1) }
             v data = load(\"x.csv\") :: X;
             v trained = data |> train(CNN, target: \"y\", epochs: 3);",
        );
        assert!(r.is_ok(), "오류: {:?}", r.errors);
    }

    #[test]
    fn conv1d_without_final_dense_warns_output_dim() {
        // `v ... = ... |> train(...)` (VarDecl path)
        let r = check(
            "type X = { a: float, b: float, y: float };
             model CNN { Conv1d(4, 3) -> ReLU() }
             v data = load(\"x.csv\") :: X;
             v trained = data |> train(CNN, target: \"y\", epochs: 3);",
        );
        assert!(r.is_ok(), "오류: {:?}", r.errors);
        assert!(
            r.warnings.iter().any(|w| w.message.contains("Dense(1)")),
            "출력 차원 경고 없음: {:?}",
            r.warnings.iter().map(|w| &w.message).collect::<Vec<_>>()
        );
    }

    #[test]
    fn run_train_without_final_dense_warns_output_dim() {
        // `run ... |> train(...)` (TrainStmt path)
        let r = check(
            "type X = { a: float, b: float, y: float };
             model CNN { Conv1d(4, 3) }
             v data = load(\"x.csv\") :: X;
             run data |> train(CNN, target: \"y\", epochs: 3);",
        );
        assert!(r.is_ok(), "오류: {:?}", r.errors);
        assert!(
            r.warnings.iter().any(|w| w.message.contains("Dense(1)")),
            "출력 차원 경고 없음: {:?}",
            r.warnings.iter().map(|w| &w.message).collect::<Vec<_>>()
        );
    }

    #[test]
    fn conv1d_with_final_dense_has_no_output_dim_warning() {
        let r = check(
            "type X = { a: float, b: float, y: float };
             model CNN { Conv1d(4, 3) -> ReLU() -> Dense(1) }
             v data = load(\"x.csv\") :: X;
             v trained = data |> train(CNN, target: \"y\", epochs: 3);",
        );
        assert!(r.is_ok(), "오류: {:?}", r.errors);
        assert!(
            r.warnings.iter().all(|w| !w.message.contains("Dense(1)")),
            "불필요한 경고: {:?}",
            r.warnings.iter().map(|w| &w.message).collect::<Vec<_>>()
        );
    }

    /// A single-feature `Conv1d(1, ..)` chain is scalar (output dim 1), so the
    /// `input_dim`-aware guard must not warn — the emitter's structural check
    /// used to over-warn here and now reuses this computation.
    #[test]
    fn conv1d_single_channel_single_feature_has_no_output_dim_warning() {
        let r = check(
            "type X = { a: float, y: float };
             model CNN { Conv1d(1, 3) -> ReLU() }
             v data = load(\"x.csv\") :: X;
             v trained = data |> train(CNN, target: \"y\", epochs: 3);",
        );
        assert!(r.is_ok(), "오류: {:?}", r.errors);
        assert!(
            r.warnings.iter().all(|w| !w.message.contains("Dense(1)")),
            "불필요한 경고: {:?}",
            r.warnings.iter().map(|w| &w.message).collect::<Vec<_>>()
        );
    }

    #[test]
    fn conv1d_zero_params_error() {
        let r = check("model M { Conv1d(0, 3) }");
        assert!(r.is_err());
        assert!(
            err_kinds(&r).iter().any(|k| k.contains("Conv1d")),
            "Conv1d 오류 없음: {:?}",
            err_kinds(&r)
        );
    }

    #[test]
    fn embedding_model_is_valid() {
        let r = check(
            "type X = { a: float, b: float, y: float };
             model Rec { Embedding(10, 4) -> ReLU() -> Dense(1) }
             v data = load(\"x.csv\") :: X;
             v trained = data |> train(Rec, target: \"y\", epochs: 3);",
        );
        assert!(r.is_ok(), "오류: {:?}", r.errors);
    }

    #[test]
    fn embedding_zero_params_error() {
        let r = check("model M { Embedding(0, 4) -> Dense(1) }");
        assert!(r.is_err());
        assert!(
            err_kinds(&r).iter().any(|k| k.contains("Embedding")),
            "Embedding 오류 없음: {:?}",
            err_kinds(&r)
        );
    }

    #[test]
    fn embedding_must_be_first_layer() {
        let r = check("model M { Dense(4) -> Embedding(10, 4) -> Dense(1) }");
        assert!(r.is_err());
        assert!(
            err_kinds(&r).iter().any(|k| k.contains("Embedding")),
            "Embedding 위치 오류 없음: {:?}",
            err_kinds(&r)
        );
    }

    #[test]
    fn embedding_per_column_vocab_is_valid() {
        let r = check(
            "type X = { a: float, b: float, y: float };
             model Rec { Embedding([3, 5], 2) -> ReLU() -> Dense(1) }
             v data = load(\"x.csv\") :: X;
             v trained = data |> train(Rec, target: \"y\", epochs: 3);",
        );
        assert!(r.is_ok(), "오류: {:?}", r.errors);
    }

    #[test]
    fn embedding_per_column_zero_entry_error() {
        let r = check("model M { Embedding([3, 0], 2) -> Dense(1) }");
        assert!(r.is_err());
        assert!(
            err_kinds(&r).iter().any(|k| k.contains("Embedding")),
            "Embedding 오류 없음: {:?}",
            err_kinds(&r)
        );
    }

    #[test]
    fn embedding_single_element_list_on_multi_column_is_error() {
        let r = check(
            "type X = { a: int, b: int, y: float };
             model Rec { Embedding([3], 2) -> ReLU() -> Dense(1) }
             v data = load(\"x.csv\") :: X;
             v trained = data |> train(Rec, target: \"y\", epochs: 3);",
        );
        assert!(r.is_err(), "단일 원소 목록이 통과함: {:?}", r.errors);
        assert!(
            err_kinds(&r).iter().any(|k| k.contains("vocab 길이 오류")),
            "Embedding vocab 길이 오류 없음: {:?}",
            err_kinds(&r)
        );
    }

    #[test]
    fn embedding_per_column_length_mismatch_on_train_stmt_is_error() {
        let r = check(
            "type X = { a: int, b: int, c: int, y: float };
             model Rec { Embedding([3, 5], 2) -> ReLU() -> Dense(1) }
             v data = load(\"x.csv\") :: X;
             run data |> train(Rec, target: \"y\", epochs: 3);",
        );
        assert!(r.is_err(), "길이 불일치가 통과함: {:?}", r.errors);
        assert!(
            err_kinds(&r).iter().any(|k| k.contains("vocab 길이 오류")),
            "Embedding vocab 길이 오류 없음: {:?}",
            err_kinds(&r)
        );
    }

    #[test]
    fn chart_checks_columns() {
        let r = check(
            "type X = { a: string, val: float };
             v p = load(\"x.csv\") :: X |> chart { type: bar, x: a, y: missing_col };",
        );
        assert!(r.is_err());
        assert!(
            err_kinds(&r)
                .iter()
                .any(|k| k.contains("SafeLoadViolation"))
        );
    }

    // ── Span (location) resolution verification ──────────────────────────────────────────────────

    #[test]
    fn source_diagnostics_carry_line_numbers() {
        let src = "type X = { a: string, val: float };\nv bad = load(\"x.csv\") :: X |> filter(missing_col > 1);\n";
        let (parse, r) = check_source(src);
        assert!(parse.is_ok(), "파싱 실패: {:?}", parse);
        assert!(r.is_err(), "오류가 있어야 함");
        let err = &r.errors[0];
        assert!(
            err.span.line >= 2,
            "오류 Span 라인이 2행이어야 함(실제 {}): {}",
            err.span.line,
            err.message
        );
        assert!(err.span.line > 0, "Span 이 0,0 이면 안 됨");
    }

    #[test]
    fn source_diagnostics_point_to_offending_identifier() {
        // missing_col only exists in the second statement, so it must point to that Span (line 2)
        let src = "type X = { missing_col: float };\nv bad = load(\"x.csv\") :: X |> filter(other_col > 1);\n";
        let (parse, r) = check_source(src);
        assert!(parse.is_ok());
        let err = r
            .errors
            .iter()
            .find(|e| e.message.contains("other_col"))
            .unwrap();
        assert!(
            err.span.line == 2,
            "오타 컬럼이 라인 2에 위치해야 함(실제 {}): {}",
            err.span.line,
            err.message
        );
    }

    #[test]
    fn program_check_has_no_span() {
        // check_program (internal path) has no Span, so it stays 0,0
        let r = check(
            "type X = { a: string };
             v bad = load(\"x.csv\") :: X |> filter(nope > 1);",
        );
        let err = &r.errors[0];
        assert_eq!(err.span.line, 0);
        assert_eq!(err.span.col, 0);
    }

    #[test]
    fn span_is_stable_when_error_message_changes() {
        // Changing the message format must not shift the Span — resolve_span
        // finds tokens directly by anchor identifier without parsing the message.
        let src = "type X = { missing_col: float };
v bad = load(\"x.csv\") :: X |> filter(other_col > 1);\n";
        let (parse, r1) = check_source(src);
        assert!(parse.is_ok());

        // Check the same source twice — message strings are identical per diagnostic, so
        // if resolve_span depended on the message (it does not here), the Span would drift.
        let (_, r2) = check_source(src);
        assert_eq!(r1.errors.len(), r2.errors.len());

        for (e1, e2) in r1.errors.iter().zip(r2.errors.iter()) {
            assert_eq!(
                e1.span, e2.span,
                "동일 소스 검사는 동일 Span 을 가져야 함: {}",
                e1.message
            );
            assert!(e1.span.line >= 1, "Span 은 0,0 이면 안 됨: {}", e1.message);
        }
    }

    #[test]
    fn span_points_to_identifier_not_first_quote() {
        // The anchor must point to the actual token location, not the first quote in the message.
        // Even if 'x.csv' (load path) appears first in the message, use the anchor (other_col) location.
        let src = "type X = { a: string };
v bad = load(\"x.csv\") :: X |> filter(other_col > 1);\n";
        let (parse, r) = check_source(src);
        assert!(parse.is_ok());
        let err = r
            .errors
            .iter()
            .find(|e| e.message.contains("other_col"))
            .unwrap();
        // other_col is inside the filter of the 2nd statement, so line 2, column > 0
        assert_eq!(err.span.line, 2);
        assert!(
            err.span.col > 0,
            "앵커 식별자의 컬럼 위치여야 함(실제 {}): {}",
            err.span.col,
            err.message
        );
    }

    #[test]
    fn fillnull_on_non_nullable_column_is_a_type_error() {
        let r = check(
            "type X = { temp: float };
             v p = load(\"x.csv\") :: X |> fillNull(\"temp\", strategy: \"mean\");",
        );
        assert!(
            r.errors.iter().any(|e| e.message.contains("Option")),
            "non-Option 컬럼에 fillNull 은 스키마 수정을 제안하는 오류여야 함: {:?}",
            r.errors
                .iter()
                .map(|e| e.message.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn fillnull_on_nullable_column_is_ok() {
        let r = check(
            "type X = { temp: Option<float> };
             v p = load(\"x.csv\") :: X |> fillNull(\"temp\", strategy: \"mean\");",
        );
        assert!(
            r.errors.is_empty(),
            "Option 컬럼에 fillNull 은 허용: {:?}",
            r.errors
        );
    }

    /// issue #165: `mode`/`ffill` preserve the column type, so they are accepted
    /// on both numeric and string columns without a type-change warning.
    #[test]
    fn fillnull_mode_and_ffill_preserve_type() {
        let r = check(
            "type X = { temp: Option<float>, label: Option<string> };
             v p = load(\"x.csv\") :: X
               |> fillNull(\"temp\", strategy: \"mode\")
               |> fillNull(\"temp\", strategy: \"ffill\")
               |> fillNull(\"label\", strategy: \"ffill\")
               |> fillNull(\"label\", strategy: \"mode\");",
        );
        assert!(r.errors.is_empty(), "mode/ffill 은 허용: {:?}", r.errors);
        assert!(
            r.warnings.is_empty(),
            "mode/ffill 은 타입 보존이라 경고가 없어야 함: {:?}",
            r.warnings
                .iter()
                .map(|w| w.message.clone())
                .collect::<Vec<_>>()
        );
    }

    // ── IR generation verification ──────────────────────────────────────────────────────────

    fn analyze(src: &str) -> (CheckResult, ir::TypedProgram) {
        let tokens = Lexer::new(src).tokenize().unwrap();
        let program = Parser::new(tokens).parse().unwrap();
        analyze_program(&program)
    }

    #[test]
    fn analyze_builds_types_models_and_pipelines() {
        let src = "type X = { a: float, b: string, y: float };
             model M { Dense(4) -> ReLU() -> Dense(1) }
             v data = load(\"x.csv\") :: X |> filter(a > 10) |> select([a, y]);
             v agged = data |> groupBy(\"a\") |> sum(\"a\");";
        let (check, ir) = analyze(src);
        assert!(check.is_ok(), "오류: {:?}", check.errors);

        assert_eq!(ir.types.len(), 1);
        assert_eq!(ir.types[0].name, "X");
        assert_eq!(ir.models.len(), 1);
        assert_eq!(ir.models[0].layers.len(), 3);
        assert_eq!(ir.pipelines.len(), 2);

        // pipeline 0: filter → select
        let p0 = &ir.pipelines[0];
        assert_eq!(p0.name.as_deref(), Some("data"));
        assert!(matches!(p0.source, ir::Source::Load { .. }));
        assert!(matches!(p0.steps[0], ir::Step::Data(ir::DataOp::Filter(_))));
        assert_eq!(
            p0.steps[0],
            ir::Step::Data(ir::DataOp::Filter(ir::TypedExpr::new(
                ir::TypedExprKind::BinOp {
                    op: crate::BinOpKind::Gt,
                    lhs: Box::new(ir::TypedExpr::new(
                        ir::TypedExprKind::Column("a".into()),
                        ir::ColType::Float,
                    )),
                    rhs: Box::new(ir::TypedExpr::new(
                        ir::TypedExprKind::Int(10),
                        ir::ColType::Int,
                    )),
                },
                ir::ColType::Bool,
            ))),
        );
        assert_eq!(
            p0.steps[1],
            ir::Step::Data(ir::DataOp::Select(vec!["a".into(), "y".into()]))
        );
        assert_eq!(p0.output_schema.names(), vec!["a", "y"]);

        // pipeline 1: groupBy → sum (aggregation preserved as GroupBy + Aggregate two steps)
        let p1 = &ir.pipelines[1];
        assert!(matches!(p1.source, ir::Source::Ref { .. }));
        assert_eq!(p1.steps[0], ir::Step::Data(ir::DataOp::GroupBy("a".into())));
        assert_eq!(
            p1.steps[1],
            ir::Step::Data(ir::DataOp::Aggregate {
                kind: ir::AggKind::Sum,
                col: "a".into(),
            })
        );
    }

    #[test]
    fn analyze_produces_ml_steps_and_train_stmt_node() {
        let src = "type X = { a: float, y: float };
             model M { Dense(4) }
             v data = load(\"x.csv\") :: X;
             v trained = data |> train(M, target: \"y\", epochs: 5);
             v pred = data |> predict(trained, as: \"p\");
             run data |> train(M, target: \"y\");";
        let (check, ir) = analyze(src);
        assert!(check.is_ok(), "오류: {:?}", check.errors);

        // trained: source Ref(data), ML(Train), yields_model=true
        let trained = &ir.pipelines[1];
        assert_eq!(trained.name.as_deref(), Some("trained"));
        assert!(matches!(
            trained.steps[0],
            ir::Step::ML(ir::MLOp::Train { .. })
        ));
        assert!(trained.yields_model);

        // pred: ML(Predict)
        let pred = &ir.pipelines[2];
        assert!(matches!(
            pred.steps[0],
            ir::Step::ML(ir::MLOp::Predict { .. })
        ));

        // TrainStmt: name None, ML(Train), yields_model=false
        let stmt = &ir.pipelines[3];
        assert_eq!(stmt.name, None);
        assert!(matches!(
            stmt.steps[0],
            ir::Step::ML(ir::MLOp::Train { .. })
        ));
        assert!(!stmt.yields_model);
    }

    #[test]
    fn analyze_orders_side_ops_between_data_ops() {
        let src = "type X = { a: float };
             v p = load(\"x.csv\") :: X |> filter(a > 0) |> withDp(epsilon: 1.0) |> select([a]);";
        let (_, ir) = analyze(src);
        let steps = &ir.pipelines[0].steps;
        assert!(matches!(steps[0], ir::Step::Data(ir::DataOp::Filter(_))));
        assert!(matches!(steps[1], ir::Step::Side(ir::SideOp::WithDp(_))));
        assert!(matches!(steps[2], ir::Step::Data(ir::DataOp::Select(_))));
    }

    #[test]
    fn compile_ir_returns_program_and_ir() {
        let src = "type X = { a: float };
             v p = load(\"x.csv\") :: X |> select([a]);";
        let (parsed, check) = compile_ir(src);
        assert!(parsed.is_ok());
        let (program, ir) = parsed.unwrap();
        assert_eq!(program.stmts.len(), 2);
        assert_eq!(ir.pipelines.len(), 1);
        assert!(check.is_ok());
    }
}
