/// xazz-compiler/src/emitter.rs — Rust code emission (Transpiler Layer) v0.16
///
/// .xzz script → standalone runnable Rust + Polars source code generator.
///
/// [v0.16 changes]
///   - BoolLit support (to_typed_polars_expr)
///   - Count(None) / Count(Some(col)) distinction
///   - code generation for new operators:
///     GroupBy + aggregation operator → .group_by([...]).agg([...]) pairing
///     OrderBy → .sort([...], SortMultipleOptions)
///     Take → .limit(n)
///     DropNull → .drop_nulls(Some(vec![...]))
///     FillNull → .with_columns([...fill_null(...)])
///   - validate_op_columns: schema validation added for the new column-argument operators
///   - Join operator code generation: .join(..., JoinArgs::new(JoinType::...))
///   - WithColumn operator code generation: .with_columns([expr.alias("name")])
///   - arithmetic operator to_typed_polars_expr: add/sub/mul/div
///
/// deduplication (single location):
///   - the expression → Polars string mapping uses the single implementation in
///     `crate::polars_text` (shared by this module and codegen.rs).
///   - the runtime op→Polars mapping exists only in xazz-exec/src/lower.rs (Typed IR).
use std::collections::HashMap;
use std::fs;

use crate::ast::{
    EmbeddingVocab, Expr, LayerKind, LoadOptions, PipelineOp, PipelineSource, Program, ScaleMethod,
    Stmt, TrainConfig,
};
use crate::policy::printer::escape;
use crate::{Codegen, Lexer, Parser, StructField};
use xazz_core::i18n::is_korean;

/// Default minibatch size for generated training when `batch:` is omitted.
///
/// Mirrors `xazz-exec`'s `DEFAULT_BATCH_SIZE` (`xazz-exec/src/dl.rs`): the
/// emitted default is `train_n.min(256)`, so small datasets stay full-batch
/// while large ones use a minibatch. Keep both constants in sync.
const DEFAULT_BATCH_SIZE: usize = 256;
/// validation split ratio upper bound (the clamp in generated code).
const MAX_VALIDATION_SPLIT: f64 = 0.9;

// ── shared Cargo.toml / runtime-file strings ────────────────────────────────
// The generated file header (`generate_rust_src`) and the `emit rust` console
// hint (`usage_hint`) both list the same dependencies and runtime files. Keep
// the version-bearing lines in one place so a version bump cannot drift between
// the two surfaces.
/// Base Polars dependency line (no comment/indent prefix).
const DEP_POLARS: &str =
    "polars      = { version = \"0.53\", features = [\"lazy\", \"csv\", \"mode\"] }";
/// CSV encoding dependency line.
const DEP_ENCODING_RS: &str = "encoding_rs = \"0.8\"";
/// Burn dependency line (DL programs only).
const DEP_BURN: &str = "burn        = { version = \"0.21\", default-features = false, features = [\"std\", \"autodiff\"] }";
/// Burn ndarray backend dependency line (DL programs only).
const DEP_BURN_NDARRAY: &str = "burn-ndarray = { version = \"0.21\", default-features = false, features = [\"std\", \"burn-autodiff\"] }";
/// serde_json dependency line (DL programs only).
const DEP_SERDE_JSON: &str = "serde_json   = \"1.0\"";
/// Burn checkpoint runtime file written by `train()` and read by `predict()`.
const CHECKPOINT_FILE: &str = "checkpoints/<Model>.json";
/// Feature-order + z-score stats sidecar written by `train()`, read by `predict()`.
const STATS_FILE: &str = "checkpoints/<Model>.stats.json";

/// Human-readable `load()` option suffix for comments, e.g. `, sep: ";", header: false`.
fn load_options_comment(options: &LoadOptions) -> String {
    let mut parts = Vec::new();
    if let Some(sep) = options.separator {
        parts.push(format!("sep: \"{}\"", sep as char));
    }
    if let Some(header) = options.has_header {
        parts.push(format!("header: {}", header));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(", {}", parts.join(", "))
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ── public entry points ───────────────────────────────────────────────────────────────
// ─────────────────────────────────────────────────────────────────────────────

/// Builds the "how to run" console hint printed after `emit rust` writes a file.
///
/// Mirrors the generated file header (`generate_rust_src`): a DL program needs the
/// Burn/serde_json dependencies and the `checkpoints/` runtime files in addition to
/// Polars, so the printed hint must list them too.
fn usage_hint(program: &Program, out_path: &str) -> String {
    let mut s = String::new();
    s.push_str("─── 실행 방법 ──────────────────────────────────────────────────\n");
    s.push_str("  1) 새 Rust 프로젝트 생성:\n");
    s.push_str("       cargo new my_analysis && cd my_analysis\n");
    s.push_str("  2) Cargo.toml 에 의존성 추가:\n");
    s.push_str(&format!("       {}\n", DEP_POLARS));
    s.push_str(&format!("       {}\n", DEP_ENCODING_RS));
    if program_has_dl(program) {
        s.push_str(&format!("       {}\n", DEP_BURN));
        s.push_str(&format!("       {}\n", DEP_BURN_NDARRAY));
        s.push_str(&format!("       {}\n", DEP_SERDE_JSON));
    }
    s.push_str(&format!(
        "  3) {} 를 src/main.rs 로 복사 후 실행:\n",
        out_path
    ));
    s.push_str("       cargo run\n");
    if program_has_dl(program) {
        s.push_str(&format!(
            "  * 런타임 파일: {} 과 {} 을 바이너리 옆에 두세요 (train() 이 생성).\n",
            CHECKPOINT_FILE, STATS_FILE
        ));
        if program_has_predict(program) {
            s.push_str(
                "    predict() 는 두 파일이 모두 필요합니다 — 먼저 학습 파이프라인을 실행하세요.\n",
            );
        }
    }
    s.push_str("────────────────────────────────────────────────────────────────\n");
    s
}

/// Converts a .xzz file into standalone runnable Rust source code.
pub fn emit_rust(
    source_path: &str,
    out_path: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    // ── Step 1: read the source file ───────────────────────────────────────────────
    let source = fs::read_to_string(source_path)
        .map_err(|e| format!("IO 에러: 파일 읽기 실패 '{}' — {}", source_path, e))?;

    // ── Step 2: lexer ────────────────────────────────────────────────────────
    let mut lexer = Lexer::new(&source);
    let tokens = lexer.tokenize().map_err(|e| format!("{}", e))?;

    // ── Step 3: parser ────────────────────────────────────────────────────────
    let mut parser = Parser::new(tokens);
    let program = parser.parse().map_err(|e| format!("{}", e))?;

    // ── Step 4: schema validation + Rust code generation ────────────────────────────────
    let rust_code = generate_rust_src(&program, source_path)?;

    // ── Step 5: output ────────────────────────────────────────────────────────
    match out_path {
        Some(path) => {
            fs::write(path, &rust_code)
                .map_err(|e| format!("IO 에러: 출력 파일 쓰기 실패 '{}' — {}", path, e))?;

            println!("✅  emit rust 완료 → {}", path);
            println!();
            print!("{}", usage_hint(&program, path));
        }
        None => println!("{}", rust_code),
    }

    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// ── internal: AST → Rust source string generation ─────────────────────────────────────────
// ─────────────────────────────────────────────────────────────────────────────

fn generate_rust_src(
    program: &Program,
    source_path: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let unsupported = |model_name: &str, config: &TrainConfig| {
        config.sweep_metric.is_classification()
            || find_model_layers(program, model_name).is_some_and(
                |layers| matches!(layers.last(), Some(LayerKind::Dense(width)) if *width > 1),
            )
    };
    if program.stmts.iter().any(|stmt| match stmt {
        Stmt::TrainStmt {
            model_name, config, ..
        } => unsupported(model_name, config),
        Stmt::VarDecl { ops, .. } => ops.iter().any(|op| match op {
            PipelineOp::Train { model_name, config } => unsupported(model_name, config),
            _ => false,
        }),
        _ => false,
    }) {
        return Err("Reference Rust emission does not support classification. Use xazz run for cross-entropy training and classification metrics.".into());
    }

    let unsupported = |config: &TrainConfig| {
        config.split_strategy != crate::ast::SplitStrategy::Sequential
            || config.time_column.is_some()
    };
    if program.stmts.iter().any(|stmt| match stmt {
        Stmt::TrainStmt { config, .. } => unsupported(config),
        Stmt::VarDecl { ops, .. } => ops.iter().any(|op| match op {
            PipelineOp::Train { config, .. } => unsupported(config),
            _ => false,
        }),
        _ => false,
    }) {
        return Err("Reference Rust emission supports sequential holdout only. Use xazz run for random, stratified or time_column validation.".into());
    }

    // ── build the global schema map ──────────────────────────────────────────────────
    let mut schema_map: HashMap<String, Vec<StructField>> = HashMap::new();
    for stmt in &program.stmts {
        if let Stmt::TypeDecl { name, fields } = stmt {
            schema_map.insert(name.clone(), fields.clone());
        }
    }

    let mut out = String::new();

    // file header
    out.push_str("// ═══════════════════════════════════════════════════════════════\n");
    out.push_str("// Auto-generated by xazzLang `emit rust`\n");
    out.push_str(&format!("// Source: {}\n", source_path));
    out.push_str("//\n");
    out.push_str("// [required Cargo.toml dependencies]\n");
    out.push_str(&format!("//   {}\n", DEP_POLARS));
    out.push_str(&format!("//   {}\n", DEP_ENCODING_RS));
    if program_has_dl(program) {
        out.push_str(&format!("//   {}\n", DEP_BURN));
        out.push_str(&format!("//   {}\n", DEP_BURN_NDARRAY));
        out.push_str(&format!("//   {}\n", DEP_SERDE_JSON));
        out.push_str("//\n");
        out.push_str("// [runtime files]\n");
        out.push_str(&format!(
            "//   {}        — Burn checkpoint saved by train()\n",
            CHECKPOINT_FILE
        ));
        out.push_str(&format!(
            "//   {}  — feature order + z-score stats; written by train(), read by predict()\n",
            STATS_FILE
        ));
        if program_has_predict(program) {
            out.push_str("//   predict() needs both files present — run the training pipeline first (or copy checkpoints/ next to the binary).\n");
        }
    }
    out.push_str("// ═══════════════════════════════════════════════════════════════\n\n");

    // imports
    out.push_str("use polars::prelude::*;\n");
    out.push_str("use encoding_rs::EUC_KR;\n");
    out.push_str("use std::io::Cursor;\n\n");

    if program_has_dl(program) {
        out.push_str(&emit_burn_imports());
        out.push('\n');
    }

    // CSV loader helper
    out.push_str(&emit_csv_loader_fn());
    out.push('\n');

    // deep-learning (Burn) model definition + training helper
    if program_has_dl(program) {
        for stmt in &program.stmts {
            if let Stmt::ModelDecl { name, layers } = stmt {
                out.push_str(&emit_dl_model_struct(name, layers));
            }
        }
        out.push_str(&emit_extract_xy_fn());
        out.push('\n');
        if program_has_sweep(program) || program_has_validation_split(program) {
            out.push_str(&emit_make_both_tensors_fn());
            out.push('\n');
        }
        if program_has_sweep(program) {
            out.push_str(&emit_dl_metrics_fn());
            out.push('\n');
            out.push_str(&emit_dl_sweep_helpers_fn());
            out.push('\n');
        }
    }

    // fn main()
    out.push_str("fn main() -> Result<(), Box<dyn std::error::Error>> {\n");

    // TypeDecl → schema comment block
    let has_schemas = program
        .stmts
        .iter()
        .any(|s| matches!(s, Stmt::TypeDecl { .. }));
    if has_schemas {
        out.push_str(
            "    // ── xazzLang Schema Definitions (reference comments) ─────────────────────\n",
        );
        for stmt in &program.stmts {
            if let Stmt::TypeDecl { name, fields } = stmt {
                out.push_str(&format!("    // type {} = {{\n", name));
                for f in fields {
                    out.push_str(&format!("    //   {:<14}: {}\n", f.name, f.field_type));
                }
                out.push_str("    // }\n");
            }
        }
        out.push_str(
            "    // ──────────────────────────────────────────────────────────────────\n\n",
        );
    }

    // per-variable schema tracking
    let mut var_col_types: HashMap<String, HashMap<String, String>> = HashMap::new();

    // VarDecl → LazyFrame pipeline
    for stmt in &program.stmts {
        if let Stmt::VarDecl {
            var_name,
            is_mut,
            source,
            ops,
        } = stmt
        {
            let mut_kw = if *is_mut { "mut " } else { "" };

            // determine active column type map
            let col_types: HashMap<String, String> = match source {
                PipelineSource::Load { schema_name, .. } => schema_map
                    .get(schema_name)
                    .map(|fields| {
                        fields
                            .iter()
                            .map(|f| (f.name.clone(), f.field_type.clone()))
                            .collect()
                    })
                    .unwrap_or_default(),
                PipelineSource::VarRef(src_var) => var_col_types
                    .get(src_var.as_str())
                    .cloned()
                    .unwrap_or_default(),
            };

            // schema validation
            if !col_types.is_empty() {
                for op in ops {
                    validate_op_columns(op, &col_types, &var_col_types, source_path)?;
                }
            }

            // code generation header
            out.push_str(&format!(
                "    // ── Pipeline: {}v {} ──────────────────────────────────────────\n",
                mut_kw, var_name
            ));

            // determine source
            match source {
                PipelineSource::Load {
                    file_path,
                    schema_name,
                    options,
                } => {
                    out.push_str(&format!(
                        "    // load(\"{}\"{}) :: {}\n",
                        escape(file_path),
                        load_options_comment(options),
                        schema_name
                    ));
                    let separator = match options.separator {
                        Some(sep) => format!("Some(b'\\x{:02x}')", sep),
                        None => "None".to_string(),
                    };
                    out.push_str(&format!(
                        "    let {}{} = load_csv(\"{}\", {}, {})? // :: {}\n",
                        mut_kw,
                        var_name,
                        escape(file_path),
                        options.has_header.unwrap_or(true),
                        separator,
                        schema_name
                    ));
                    out.push_str("        .lazy()\n");
                }
                PipelineSource::VarRef(src_var) => {
                    out.push_str(&format!(
                        "    let {}{} = {}.clone().lazy()\n",
                        mut_kw, var_name, src_var
                    ));
                }
            }

            // ── pipeline operator chaining ─────────────────────────────────────
            // GroupBy+agg pattern: save GroupBy, then merge with the next aggregate operator for output
            let mut has_count = false;
            let mut pending_group_col: Option<String> = None;
            // `v m = ... |> train(...)` — train is terminal (runtime returns the
            // trained model and ignores later ops), so capture it and emit the
            // real Burn training block instead of a placeholder comment.
            let mut train_terminal: Option<(&str, &TrainConfig)> = None;
            // Whether the lazy chain for this variable is currently open (i.e. the
            // last emitted line is a `.lazy()`/method call awaiting `.collect()?;`).
            // `predict()` must break the lazy chain to run Burn inference eagerly,
            // then the following ops restart a fresh lazy chain (`needs_relazy`).
            let mut chain_open = true;
            let mut needs_relazy = false;

            for op in ops {
                if needs_relazy {
                    out.push_str(&format!(
                        "    let {}{} = {}.clone().lazy()\n",
                        mut_kw, var_name, var_name
                    ));
                    chain_open = true;
                    needs_relazy = false;
                }
                match op {
                    PipelineOp::Filter(expr) => {
                        let polars_expr = to_typed_polars_expr(expr, &col_types);
                        out.push_str(&format!(
                            "        .filter({})  // |> filter({})\n",
                            polars_expr,
                            Codegen::expr_to_xzz(expr)
                        ));
                    }
                    PipelineOp::Select(cols) => {
                        let polars_cols: Vec<String> = cols
                            .iter()
                            .map(|c| format!("col(\"{}\")", escape(c)))
                            .collect();
                        out.push_str(&format!(
                            "        .select([{}])  // |> select([{}])\n",
                            polars_cols.join(", "),
                            cols.join(", ")
                        ));
                    }
                    PipelineOp::Count(None) => {
                        // count (no arg): only set the flag for row-count output
                        has_count = true;
                    }

                    // ── GroupBy storage ───────────────────────────────────────────
                    PipelineOp::GroupBy(group_col) => {
                        pending_group_col = Some(group_col.clone());
                    }

                    // ── aggregate operators: with or without GroupBy ─────────────────
                    PipelineOp::Count(Some(agg_col)) => {
                        let agg = crate::polars_text::agg_expr_to_polars(
                            crate::ir::AggKind::Count,
                            agg_col,
                        );
                        if let Some(gc) = pending_group_col.take() {
                            out.push_str(&format!(
                                "        .group_by([col(\"{}\")])\n        .agg([{}])  // |> groupBy(\"{}\") |> count(\"{}\")\n",
                                escape(&gc), agg, gc, agg_col
                            ));
                        } else {
                            out.push_str(&format!(
                                "        .select([{}])  // |> count(\"{}\")\n",
                                agg, agg_col
                            ));
                        }
                    }
                    PipelineOp::Sum(agg_col) => {
                        let agg = crate::polars_text::agg_expr_to_polars(
                            crate::ir::AggKind::Sum,
                            agg_col,
                        );
                        if let Some(gc) = pending_group_col.take() {
                            out.push_str(&format!(
                                "        .group_by([col(\"{}\")])\n        .agg([{}])  // |> groupBy(\"{}\") |> sum(\"{}\")\n",
                                escape(&gc), agg, gc, agg_col
                            ));
                        } else {
                            out.push_str(&format!(
                                "        .select([{}])  // |> sum(\"{}\")\n",
                                agg, agg_col
                            ));
                        }
                    }
                    PipelineOp::Mean(agg_col) => {
                        let agg = crate::polars_text::agg_expr_to_polars(
                            crate::ir::AggKind::Mean,
                            agg_col,
                        );
                        if let Some(gc) = pending_group_col.take() {
                            out.push_str(&format!(
                                "        .group_by([col(\"{}\")])\n        .agg([{}])  // |> groupBy(\"{}\") |> mean(\"{}\")\n",
                                escape(&gc), agg, gc, agg_col
                            ));
                        } else {
                            out.push_str(&format!(
                                "        .select([{}])  // |> mean(\"{}\")\n",
                                agg, agg_col
                            ));
                        }
                    }
                    PipelineOp::Min(agg_col) => {
                        let agg = crate::polars_text::agg_expr_to_polars(
                            crate::ir::AggKind::Min,
                            agg_col,
                        );
                        if let Some(gc) = pending_group_col.take() {
                            out.push_str(&format!(
                                "        .group_by([col(\"{}\")])\n        .agg([{}])  // |> groupBy(\"{}\") |> min(\"{}\")\n",
                                escape(&gc), agg, gc, agg_col
                            ));
                        } else {
                            out.push_str(&format!(
                                "        .select([{}])  // |> min(\"{}\")\n",
                                agg, agg_col
                            ));
                        }
                    }
                    PipelineOp::Max(agg_col) => {
                        let agg = crate::polars_text::agg_expr_to_polars(
                            crate::ir::AggKind::Max,
                            agg_col,
                        );
                        if let Some(gc) = pending_group_col.take() {
                            out.push_str(&format!(
                                "        .group_by([col(\"{}\")])\n        .agg([{}])  // |> groupBy(\"{}\") |> max(\"{}\")\n",
                                escape(&gc), agg, gc, agg_col
                            ));
                        } else {
                            out.push_str(&format!(
                                "        .select([{}])  // |> max(\"{}\")\n",
                                agg, agg_col
                            ));
                        }
                    }

                    // ── sorting / slicing ────────────────────────────────────────
                    PipelineOp::OrderBy {
                        col: sort_col,
                        desc,
                    } => {
                        out.push_str(&format!(
                            "        .sort([\"{}\"], SortMultipleOptions::default().with_order_descending({}))  // |> orderBy(\"{}\", desc: {})\n",
                            escape(sort_col), desc, sort_col, desc
                        ));
                    }
                    PipelineOp::Take(n) => {
                        out.push_str(&format!("        .limit({})  // |> take({})\n", n, n));
                    }

                    // ── Null handling ──────────────────────────────────────────────
                    PipelineOp::DropNull(drop_col) => {
                        out.push_str(&format!(
                            "        .drop_nulls(Some(vec![col(\"{}\")]))  // |> dropNull(\"{}\")\n",
                            escape(drop_col), drop_col
                        ));
                    }
                    PipelineOp::FillNull {
                        col: fill_col,
                        value,
                    } => {
                        let expr = crate::polars_text::fill_null_expr_to_polars(value, fill_col);
                        out.push_str(&format!(
                            "        .with_columns([{}])  // |> fillNull(\"{}\", ...)\n",
                            expr, fill_col
                        ));
                    }

                    // ── v0.16+ / v0.21 Join ────────────────────────────────────
                    PipelineOp::Join {
                        other,
                        left_on,
                        right_on,
                        how,
                    } => {
                        let left_cols: Vec<String> = left_on
                            .iter()
                            .map(|k| format!("col(\"{}\")", escape(k)))
                            .collect();
                        let right_cols: Vec<String> = right_on
                            .iter()
                            .map(|k| format!("col(\"{}\")", escape(k)))
                            .collect();
                        out.push_str(&format!(
                            "        .join(\n            {}.clone().lazy(),\n            [{}],\n            [{}],\n            JoinArgs::new({}),\n        )  // |> join({}, left_on: {:?}, right_on: {:?})\n",
                            other,
                            left_cols.join(", "),
                            right_cols.join(", "),
                            how.as_polars_str(),
                            other,
                            left_on,
                            right_on
                        ));
                    }

                    // ── v0.16+ WithColumn ──────────────────────────────────────
                    PipelineOp::WithColumn {
                        name: col_name,
                        expr,
                    } => {
                        let polars_expr = to_typed_polars_expr(expr, &col_types);
                        out.push_str(&format!(
                            "        .with_columns([{}.alias(\"{}\")])  // |> withColumn(\"{}\", {})\n",
                            polars_expr,
                            escape(col_name),
                            col_name,
                            Codegen::expr_to_xzz(expr)
                        ));
                    }

                    // ── Chart: unsupported by emitter (runtime only) ──────────────
                    PipelineOp::Chart(config) => {
                        out.push_str(&format!(
                            "        // |> chart {{ type: {} }}  →  [xazz:chart] JSON output\n",
                            config.chart_type.as_str()
                        ));
                    }

                    // ── v0.20 Cast ─────────────────────────────────────────────
                    PipelineOp::Cast {
                        col: cast_col,
                        to_type,
                    } => {
                        let polars_type = crate::polars_text::cast_dtype_to_polars(to_type);
                        out.push_str(&format!(
                            "        .with_columns([col(\"{}\").cast({})])  // |> cast(\"{}\", \"{}\")\n",
                            escape(cast_col), polars_type, cast_col, to_type
                        ));
                    }

                    // ── Rename ─────────────────────────────────────────────────
                    PipelineOp::Rename { old_name, new_name } => {
                        out.push_str(&format!(
                            "        .rename([\"{}\"], [\"{}\"], false)  // |> rename(\"{}\", \"{}\")\n",
                            old_name, new_name, old_name, new_name
                        ));
                    }

                    // ── Replace ────────────────────────────────────────────────
                    PipelineOp::Replace {
                        col: rep_col,
                        from,
                        to,
                    } => {
                        out.push_str(&format!(
                            "        .with_columns([col(\"{}\").str().replace(lit(\"{}\"), lit(\"{}\"), false).alias(\"{}\")])  // |> replace(\"{}\", \"{}\", \"{}\")\n",
                            escape(rep_col), escape(from), escape(to), escape(rep_col), escape(rep_col), escape(from), escape(to)
                        ));
                    }

                    // ── v0.22 sample(n) / sample(n, seed: 42) ──────────────────
                    PipelineOp::Sample { n, seed } => match seed {
                        Some(s) => {
                            out.push_str(&format!(
                                "        .collect()?.sample_n_literal({}, false, false, Some({}))?.lazy()  // |> sample({}, seed: {})\n",
                                n, s, n, s
                            ));
                        }
                        None => {
                            out.push_str(&format!(
                                "        .collect()?.sample_n_literal({}, false, false, None)?.lazy()  // |> sample({})\n",
                                n, n
                            ));
                        }
                    },

                    // ── v0.22 median / variance / std aggregates ─────────────────────
                    PipelineOp::Median(agg_col) => {
                        let agg = crate::polars_text::agg_expr_to_polars(
                            crate::ir::AggKind::Median,
                            agg_col,
                        );
                        if let Some(gc) = pending_group_col.take() {
                            out.push_str(&format!(
                                "        .group_by([col(\"{}\")])\n        .agg([{}])  // |> groupBy(\"{}\") |> median(\"{}\")\n",
                                escape(&gc), agg, gc, agg_col
                            ));
                        } else {
                            out.push_str(&format!(
                                "        .select([{}])  // |> median(\"{}\")\n",
                                agg, agg_col
                            ));
                        }
                    }
                    PipelineOp::Variance(agg_col) => {
                        let agg = crate::polars_text::agg_expr_to_polars(
                            crate::ir::AggKind::Variance,
                            agg_col,
                        );
                        if let Some(gc) = pending_group_col.take() {
                            out.push_str(&format!(
                                "        .group_by([col(\"{}\")])\n        .agg([{}])  // |> groupBy(\"{}\") |> variance(\"{}\")\n",
                                escape(&gc), agg, gc, agg_col
                            ));
                        } else {
                            out.push_str(&format!(
                                "        .select([{}])  // |> variance(\"{}\")\n",
                                agg, agg_col
                            ));
                        }
                    }
                    PipelineOp::Std(agg_col) => {
                        let agg = crate::polars_text::agg_expr_to_polars(
                            crate::ir::AggKind::Std,
                            agg_col,
                        );
                        if let Some(gc) = pending_group_col.take() {
                            out.push_str(&format!(
                                "        .group_by([col(\"{}\")])\n        .agg([{}])  // |> groupBy(\"{}\") |> std(\"{}\")\n",
                                escape(&gc), agg, gc, agg_col
                            ));
                        } else {
                            out.push_str(&format!(
                                "        .select([{}])  // |> std(\"{}\")\n",
                                agg, agg_col
                            ));
                        }
                    }
                    PipelineOp::Skew(agg_col) => {
                        let agg = crate::polars_text::agg_expr_to_polars(
                            crate::ir::AggKind::Skew,
                            agg_col,
                        );
                        if let Some(gc) = pending_group_col.take() {
                            out.push_str(&format!(
                                "        .group_by([col(\"{}\")])\n        .agg([{}])  // |> groupBy(\"{}\") |> skew(\"{}\")\n",
                                escape(&gc), agg, gc, agg_col
                            ));
                        } else {
                            out.push_str(&format!(
                                "        .select([{}])  // |> skew(\"{}\")\n",
                                agg, agg_col
                            ));
                        }
                    }
                    PipelineOp::Kurtosis(agg_col) => {
                        let agg = crate::polars_text::agg_expr_to_polars(
                            crate::ir::AggKind::Kurtosis,
                            agg_col,
                        );
                        if let Some(gc) = pending_group_col.take() {
                            out.push_str(&format!(
                                "        .group_by([col(\"{}\")])\n        .agg([{}])  // |> groupBy(\"{}\") |> kurtosis(\"{}\")\n",
                                escape(&gc), agg, gc, agg_col
                            ));
                        } else {
                            out.push_str(&format!(
                                "        .select([{}])  // |> kurtosis(\"{}\")\n",
                                agg, agg_col
                            ));
                        }
                    }
                    PipelineOp::Quantile { col: q_col, q } => {
                        let agg = format!(
                            "col(\"{}\").quantile(lit({}), QuantileMethod::Linear)",
                            escape(q_col),
                            q
                        );
                        if let Some(gc) = pending_group_col.take() {
                            out.push_str(&format!(
                                "        .group_by([col(\"{}\")])\n        .agg([{}])  // |> groupBy(\"{}\") |> quantile(\"{}\", {})\n",
                                escape(&gc), agg, gc, q_col, q
                            ));
                        } else {
                            out.push_str(&format!(
                                "        .select([{}])  // |> quantile(\"{}\", {})\n",
                                agg, q_col, q
                            ));
                        }
                    }
                    PipelineOp::Corr { a, b } => {
                        let agg = format!(
                            "((col(\"{a}\") * col(\"{b}\")).mean() - col(\"{a}\").mean() * col(\"{b}\").mean()) / (col(\"{a}\").std(0) * col(\"{b}\").std(0))",
                            a = escape(a),
                            b = escape(b)
                        );
                        if let Some(gc) = pending_group_col.take() {
                            out.push_str(&format!(
                                "        .group_by([col(\"{}\")])\n        .agg([{}])  // |> groupBy(\"{}\") |> corr(\"{}\", \"{}\")\n",
                                escape(&gc), agg, gc, a, b
                            ));
                        } else {
                            out.push_str(&format!(
                                "        .select([{}])  // |> corr(\"{}\", \"{}\")\n",
                                agg, a, b
                            ));
                        }
                    }
                    // ── #164 histogram — runtime-only binning (reference emit) ──────
                    PipelineOp::Histogram { col: h_col, bins } => {
                        out.push_str(&format!(
                            "        // |> histogram(\"{}\", bins: {})  →  [xazz:result] bin/n rows (runtime only)\n",
                            escape(h_col), bins
                        ));
                    }
                    // ── #164 outlierIqr — runtime-only IQR filter (reference emit) ──
                    PipelineOp::OutlierIqr { col: o_col, factor } => {
                        out.push_str(&format!(
                            "        // |> outlierIqr(\"{}\", factor: {})  →  IQR filter applied at xazz execution\n",
                            escape(o_col), factor
                        ));
                    }
                    // ── #165 scale — center/spread are computed over the frame and
                    //    applied as literals, mirroring xazz-exec lower.rs so the
                    //    emitted reference code matches `xazz run` (including the
                    //    degenerate-spread fallback that maps a constant column to 0).
                    PipelineOp::Scale {
                        col: s_col,
                        method,
                        as_col,
                    } => {
                        // Terminate the pending lazy chain (without collecting) so
                        // the frame can be scanned for center/spread, like the
                        // runtime does. `predict` may have left a materialized
                        // DataFrame behind, hence the `was_lazy` branch.
                        let was_lazy = chain_open;
                        if was_lazy {
                            // Terminate the chain. Attach the `;` to the last
                            // method line, but keep it on its own line when a
                            // comment-only op (e.g. histogram) is last so it is
                            // not swallowed by the comment.
                            let last_is_method = out
                                .rsplit('\n')
                                .find(|l| !l.trim().is_empty())
                                .is_some_and(|l| l.trim_start().starts_with('.'));
                            if last_is_method {
                                out.pop();
                            }
                            out.push_str(";\n");
                        }
                        let frame = if was_lazy {
                            format!("{var_name}.clone()")
                        } else {
                            format!("{var_name}.clone().lazy()")
                        };
                        let target = as_col.as_deref().unwrap_or(s_col.as_str());
                        let fc = format!("col(\"{}\").cast(DataType::Float64)", escape(s_col));
                        let (center_expr, spread_expr) = match method {
                            ScaleMethod::ZScore => (format!("{fc}.mean()"), format!("{fc}.std(1)")),
                            ScaleMethod::MinMax => {
                                (format!("{fc}.min()"), format!("({fc}.max() - {fc}.min())"))
                            }
                            ScaleMethod::Robust => (
                                format!("{fc}.median()"),
                                format!(
                                    "({fc}.quantile(lit(0.75), QuantileMethod::Linear) - {fc}.quantile(lit(0.25), QuantileMethod::Linear))"
                                ),
                            ),
                        };
                        let as_arg = match as_col {
                            Some(name) => format!(", as: \"{}\"", escape(name)),
                            None => String::new(),
                        };
                        out.push_str(&format!(
                            "    // ── scale: {var} |> scale(\"{col}\", method: \"{method}\"{as_arg}) ──\n",
                            var = var_name,
                            col = escape(s_col),
                            method = method.as_str(),
                        ));
                        out.push_str(&format!(
                            "    let __xz_stats = {frame}\n        .select([{center}.alias(\"c\"), {spread}.alias(\"s\")])\n        .collect()?;\n",
                            center = center_expr,
                            spread = spread_expr,
                        ));
                        out.push_str("    let __xz_stat = |name: &str| -> Option<f64> {\n        __xz_stats.column(name).ok().and_then(|c| c.f64().ok()).and_then(|c| c.get(0))\n    };\n");
                        out.push_str("    let __xz_center = __xz_stat(\"c\").filter(|v| v.is_finite()).unwrap_or(0.0);\n");
                        out.push_str("    let __xz_spread = __xz_stat(\"s\").filter(|v| v.is_finite() && *v != 0.0).unwrap_or(1.0);\n");
                        // Rebind as a lazy frame and keep the chain open so the
                        // following operators append to `.with_columns([...])`.
                        let base = if was_lazy {
                            var_name.to_string()
                        } else {
                            format!("{var_name}.clone().lazy()")
                        };
                        out.push_str(&format!(
                            "    let {var} = {base}\n        .with_columns([((col(\"{src}\").cast(DataType::Float64) - lit(__xz_center)) / lit(__xz_spread)).alias(\"{target}\")])\n",
                            var = var_name,
                            src = escape(s_col),
                            target = escape(target),
                        ));
                        chain_open = true;
                    }
                    // ── v0.23 agg([...]) — multi-aggregation in one pass ─────────────
                    PipelineOp::Agg(specs) => {
                        let aggs: Vec<String> = specs
                            .iter()
                            .map(|s| {
                                crate::polars_text::agg_expr_to_polars_aliased(
                                    crate::ir::AggKind::from(s.func),
                                    &s.col,
                                )
                            })
                            .collect();
                        let joined = aggs.join(", ");
                        if let Some(gc) = pending_group_col.take() {
                            out.push_str(&format!(
                                "        .group_by([col(\"{}\")])\n        .agg([{}])  // |> groupBy(\"{}\") |> agg([...])\n",
                                escape(&gc), joined, gc
                            ));
                        } else {
                            out.push_str(&format!(
                                "        .select([{}])  // |> agg([...])\n",
                                joined
                            ));
                        }
                    }
                    // ── v0.5 deep-learning operator: terminal train() emits a real Burn block ──
                    PipelineOp::Train { model_name, config } => {
                        train_terminal = Some((model_name.as_str(), config));
                        break;
                    }
                    PipelineOp::Predict { model_var, as_col } => {
                        // Break the pending lazy chain so the frame is materialized
                        // and the trained checkpoint can be run through Burn.
                        if chain_open {
                            out.push_str("        .collect()?;\n");
                            chain_open = false;
                        }
                        match find_model_binding(program, model_var) {
                            Some(binding) if !binding.config.is_sweep() => {
                                // predict() appends one column; a final layer that is
                                // not Dense(1) makes forward() return several values
                                // per row, so the emitted with_column(...) would get
                                // n * out_dim values for n rows and fail at runtime.
                                // Fall back to a comment like the sweep/unbound cases.
                                if predict_output_is_non_scalar(program, binding.model_name) {
                                    out.push_str(&format!(
                                        "    // |> predict({model_var}, as: ...) — 모델 '{}' 의 마지막 레이어가 Dense(1) 이 아니어서 emit 미지원 (xazz 실행 시 반영)\n",
                                        binding.model_name
                                    ));
                                } else {
                                    out.push_str(&emit_dl_predict_call(
                                        var_name,
                                        binding.model_name,
                                        &binding.config.target,
                                        as_col.as_deref(),
                                        binding.embedding_input,
                                    ));
                                }
                            }
                            Some(_) => {
                                out.push_str(&format!(
                                    "    // |> predict({model_var}, as: ...) — 스윕 모델은 예측 대상 체크포인트가 모호해 emit 미지원 (xazz 실행 시 반영)\n"
                                ));
                            }
                            None => {
                                out.push_str(&format!(
                                    "    // |> predict({model_var}, as: ...) — 같은 프로그램에서 학습된 모델 변수를 찾을 수 없어 emit 미지원 (xazz 실행 시 반영)\n"
                                ));
                            }
                        }
                        needs_relazy = true;
                    }
                    // ── v0.6 withDp — in emit rust, delegate DP injection to runtime ──
                    PipelineOp::WithDp(args) => {
                        out.push_str(&format!(
                            "        // |> withDp(epsilon: {}, mechanism: {})  → DP noise injected at xazz execution\n",
                            args.epsilon,
                            args.mechanism.as_str()
                        ));
                    }
                    // ── v0.3.2 save — writes the result artifact at xazz execution (issue #52) ──
                    PipelineOp::Save { path, format } => {
                        out.push_str(&format!(
                            "        // |> save(\"{}\", format: \"{}\")  → result artifact written at xazz execution\n",
                            path, format.as_str()
                        ));
                    }
                }
            }

            // collect (predict may have already closed the chain and produced the
            // frame eagerly, in which case there is no open lazy chain to close)
            if chain_open {
                out.push_str("        .collect()?;\n");
            }

            // terminal train(): the collected frame is the training data and the
            // variable itself denotes the trained model (mirrors the runtime).
            if let Some((model_name, config)) = train_terminal {
                let embedding_input = program.stmts.iter().any(|s| {
                    matches!(s, Stmt::ModelDecl { name, layers }
                        if name == model_name
                            && matches!(layers.first(), Some(LayerKind::Embedding { .. })))
                });
                let input_dim = (!col_types.is_empty())
                    .then(|| numeric_feature_count(&col_types, &config.target));
                warn_emit_output_dim(program, model_name, input_dim);
                if let Some(layers) = find_model_layers(program, model_name)
                    && let Some(message) =
                        embedding_vocab_emit_error(layers, &config.target, &col_types)
                {
                    return Err(message.into());
                }
                out.push_str(&emit_dl_train_call(
                    var_name,
                    model_name,
                    config,
                    embedding_input,
                ));
                out.push('\n');
                continue;
            }

            // result output
            if has_count {
                out.push_str(&format!(
                    "    println!(\"[{}] count = {{}}\", {}.height());\n",
                    var_name, var_name
                ));
            } else {
                out.push_str(&format!(
                    "    println!(\"[{}]\\n{{}}\", {});\n",
                    var_name, var_name
                ));
            }
            out.push('\n');

            if !col_types.is_empty() {
                var_col_types.insert(var_name.clone(), col_types);
            }
        }
    }

    // deep-learning (Burn) training statement execution
    for stmt in &program.stmts {
        if let Stmt::TrainStmt {
            source_var,
            model_name,
            config,
        } = stmt
        {
            let embedding_input = program.stmts.iter().any(|s| {
                matches!(s, Stmt::ModelDecl { name, layers }
                    if name == model_name
                        && matches!(layers.first(), Some(LayerKind::Embedding { .. })))
            });
            let input_dim = var_col_types
                .get(source_var.as_str())
                .map(|ct| numeric_feature_count(ct, &config.target));
            warn_emit_output_dim(program, model_name, input_dim);
            if let Some(layers) = find_model_layers(program, model_name)
                && let Some(col_types) = var_col_types.get(source_var.as_str())
                && let Some(message) = embedding_vocab_emit_error(layers, &config.target, col_types)
            {
                return Err(message.into());
            }
            out.push_str(&emit_dl_train_call(
                source_var,
                model_name,
                config,
                embedding_input,
            ));
        }
    }

    out.push_str("    Ok(())\n");
    out.push_str("}\n");

    Ok(out)
}

// ─────────────────────────────────────────────────────────────────────────────
// ── deep-learning (Burn) code generation (v0.4) ─────────────────────────────
// ─────────────────────────────────────────────────────────────────────────────

/// Returns whether the script contains DL statements (ModelDecl / TrainStmt /
/// a `v m = ... |> train(...)` VarDecl whose ops include a train op).
fn program_has_dl(program: &Program) -> bool {
    program
        .stmts
        .iter()
        .any(|s| matches!(s, Stmt::ModelDecl { .. }))
        || program_has_train(program)
}

/// Returns whether the script runs any `train(...)` — a `TrainStmt` or a
/// `v m = ... |> train(...)` VarDecl whose ops include a train op (sweeps included).
///
/// This is the detection the CLI uses to raise the runner's default execution
/// timeout for long DL pipelines (#103): a `model { ... }` declaration alone does
/// not train, so it is intentionally excluded.
pub fn program_has_train(program: &Program) -> bool {
    program.stmts.iter().any(|s| match s {
        Stmt::TrainStmt { .. } => true,
        Stmt::VarDecl { ops, .. } => ops.iter().any(|op| matches!(op, PipelineOp::Train { .. })),
        _ => false,
    })
}

/// Lexes and parses `.xzz` source and reports whether it runs any `train(...)`.
///
/// Returns `false` on a lexer/parser error (the caller only uses this as a
/// best-effort timeout hint; parse failures are surfaced elsewhere).
pub fn source_has_train(source: &str) -> bool {
    let Ok(tokens) = Lexer::new(source).tokenize() else {
        return false;
    };
    let Ok(program) = Parser::new(tokens).parse() else {
        return false;
    };
    program_has_train(&program)
}

/// Returns whether the script runs `predict(...)`, whose emitted code reads the
/// checkpoint + normalization stats sidecar that `train()` writes.
fn program_has_predict(program: &Program) -> bool {
    program.stmts.iter().any(|s| match s {
        Stmt::VarDecl { ops, .. } => ops
            .iter()
            .any(|op| matches!(op, PipelineOp::Predict { .. })),
        _ => false,
    })
}

/// Returns whether any `train(...)` in the script is a hyperparameter sweep
/// (a grid on `epochs`/`lr`/`batch`/`metric`/`sort`/`top`/`tiebreak`). The
/// emitted `XzSweepRow`/`xz_sweep_compare`/`xz_regression_metrics` helpers are
/// only referenced by the sweep code path, so non-sweep programs must not emit
/// them (otherwise the generated code has unused items / `dead_code` warnings).
fn program_has_sweep(program: &Program) -> bool {
    program.stmts.iter().any(|s| match s {
        Stmt::TrainStmt { config, .. } => config.is_sweep(),
        Stmt::VarDecl { ops, .. } => ops.iter().any(|op| match op {
            PipelineOp::Train { config, .. } => config.is_sweep(),
            _ => false,
        }),
        _ => false,
    })
}

/// Returns whether any non-sweep `train(...)` in the script holds out a
/// validation split, so the emitted code needs the contiguous-range batch slicer
/// (`make_both_tensors`) to compute its per-epoch validation loss (D3 parity with
/// `xazz-exec`). Sweeps always need the helper too, which [`program_has_sweep`]
/// already covers; keeping this separate avoids emitting it for programs that
/// never reference it (no unused-item warnings).
fn program_has_validation_split(program: &Program) -> bool {
    program.stmts.iter().any(|s| match s {
        Stmt::TrainStmt { config, .. } => config.validation_split.is_some_and(|v| v > 0.0),
        Stmt::VarDecl { ops, .. } => ops.iter().any(|op| match op {
            PipelineOp::Train { config, .. } => config.validation_split.is_some_and(|v| v > 0.0),
            _ => false,
        }),
        _ => false,
    })
}

/// Burn import block.
fn emit_burn_imports() -> String {
    r#"use burn::{
    backend::Autodiff,
    module::Module,
    nn::{Linear, LinearConfig, PaddingConfig1d, conv::{Conv1d, Conv1dConfig}, Embedding, EmbeddingConfig},
    optim::{AdamConfig, GradientsParams, Optimizer},
    record::{FullPrecisionSettings, PrettyJsonFileRecorder},
    tensor::{
        Device, Tensor, TensorData,
        activation::{relu, sigmoid, softmax, tanh},
        backend::Backend,
    },
};
use burn_ndarray::NdArray;

type TrainBackend = Autodiff<NdArray<f32>>;
"#
    .to_string()
}

/// One compiled forward op from the DSL layer chain — activation calls attach to
/// the immediately preceding Dense/Conv1d layer (same semantics as `dl.rs`).
enum DlLayer {
    /// Dense(units, activation)
    Dense(usize, String),
    /// Conv1d(out_channels, kernel_size, activation)
    Conv1d(usize, usize, String),
    /// Embedding(vocab, embed_dim, activation)
    Embedding(EmbeddingVocab, usize, String),
}

/// Normalizes a DSL layer chain into ordered Dense/Conv1d specs.
fn dl_layer_specs(layers: &[LayerKind]) -> Vec<DlLayer> {
    let mut specs: Vec<DlLayer> = Vec::new();
    for layer in layers {
        match layer {
            LayerKind::Dense(n) if *n > 0 => specs.push(DlLayer::Dense(*n, String::from("None"))),
            LayerKind::Dense(_) => {}
            LayerKind::Conv1d {
                out_channels,
                kernel_size,
            } if *out_channels > 0 && *kernel_size > 0 => specs.push(DlLayer::Conv1d(
                *out_channels,
                *kernel_size,
                String::from("None"),
            )),
            LayerKind::Conv1d { .. } => {}
            LayerKind::Embedding { vocab, embed_dim } if vocab.is_valid() && *embed_dim > 0 => {
                specs.push(DlLayer::Embedding(
                    vocab.clone(),
                    *embed_dim,
                    String::from("None"),
                ))
            }
            LayerKind::Embedding { .. } => {}
            LayerKind::ReLU => set_dl_act(&mut specs, "relu"),
            LayerKind::Sigmoid => set_dl_act(&mut specs, "sigmoid"),
            LayerKind::Tanh => set_dl_act(&mut specs, "tanh"),
            LayerKind::Softmax => set_dl_act(&mut specs, "softmax"),
            LayerKind::Dropout(_) | LayerKind::BatchNorm => {}
        }
    }
    specs
}

fn set_dl_act(specs: &mut [DlLayer], act: &str) {
    if let Some(last) = specs.last_mut() {
        match last {
            DlLayer::Dense(_, a) | DlLayer::Conv1d(_, _, a) | DlLayer::Embedding(_, _, a) => {
                *a = act.to_string()
            }
        }
    }
}

/// Returns the declared layers of a model, if any.
fn find_model_layers<'a>(program: &'a Program, model_name: &str) -> Option<&'a [LayerKind]> {
    program.stmts.iter().find_map(|stmt| match stmt {
        Stmt::ModelDecl { name, layers } if name == model_name => Some(layers.as_slice()),
        _ => None,
    })
}

/// Emit-stage counterpart to `checker::warn_model_output_dim`.
///
/// A scalar regression target needs the model's final output to be a single value;
/// a chain ending in Conv1d/Embedding (or `Dense(n)` with `n != 1`) makes the
/// generated `forward` return several values, so training broadcasts the target
/// and `predict()` later fails. The runtime is already fail-closed; this surfaces
/// the same problem when `xazz emit rust` runs, before the generated program is
/// compiled.
///
/// When `input_dim` (the numeric feature count) is known, the warning reuses the
/// checker's dimension computation so it agrees with `checker::warn_model_output_dim`
/// — e.g. `Conv1d(1, ..)` on a single feature is scalar and must not warn. Without a
/// schema it falls back to the structural check (final layer must be `Dense(1)`).
/// `None` return means no warning.
fn emit_output_dim_warning(
    model_name: &str,
    layers: &[LayerKind],
    input_dim: Option<usize>,
) -> Option<String> {
    let specs = dl_layer_specs(layers);
    let mismatch = match input_dim {
        Some(dim) => crate::checker::model_output_dim_mismatch(layers, dim),
        None => !specs.is_empty() && !matches!(specs.last(), Some(DlLayer::Dense(1, _))),
    };
    if !mismatch {
        return None;
    }
    Some(if is_korean() {
        format!(
            "emit rust : 모델 '{model_name}' 의 마지막 레이어가 Dense(1) 이 아닙니다. 스칼라 타겟 회귀에서는 학습이 타겟을 브로드캐스트하고 predict() 가 실패합니다. 마지막에 Dense(1) 을 추가하세요."
        )
    } else {
        format!(
            "emit rust : model '{model_name}' does not end with Dense(1); a single scalar target will be broadcast and predict() will fail. Add a final Dense(1)."
        )
    })
}

/// Looks up a model's layers and prints the emit-stage output-dimension warning
/// (if any) to stderr. Shared by the `TrainStmt` and VarDecl `train()` paths.
/// `input_dim` is the training source's numeric feature count when its schema is
/// known, so the warning matches the checker instead of over-warning.
fn warn_emit_output_dim(program: &Program, model_name: &str, input_dim: Option<usize>) {
    if let Some(layers) = find_model_layers(program, model_name)
        && let Some(msg) = emit_output_dim_warning(model_name, layers, input_dim)
    {
        eprintln!("[xazz] {msg}");
    }
}

/// Whether `emit rust` cannot reproduce a `predict()` for this model because its
/// final layer is not `Dense(1)`.
///
/// `predict()` appends a single column, so a multi-output forward would hand
/// `with_column` `n * out_dim` values for `n` rows and fail at runtime. The runtime
/// decodes classification logits (`Dense(k > 1)`) itself but is fail-closed for other
/// final layers; the emitter does neither, so it degrades to a comment instead of
/// emitting a guaranteed-to-fail block. Mirrors [`emit_output_dim_warning`]'s
/// structural check (it warns for any final layer that is not `Dense(1)`).
fn predict_output_is_non_scalar(program: &Program, model_name: &str) -> bool {
    find_model_layers(program, model_name)
        .is_some_and(|layers| emit_output_dim_warning(model_name, layers, None).is_some())
}

/// Whether a schema field type counts as a numeric feature (`int`/`float`,
/// including `Option<...>`). Mirrors the checker's numeric classification.
fn is_numeric_field_type(field_type: &str) -> bool {
    let inner = field_type
        .strip_prefix("Option<")
        .and_then(|t| t.strip_suffix('>'))
        .unwrap_or(field_type);
    matches!(inner, "int" | "float")
}

/// Counts numeric feature columns (everything except the target) in a column type
/// map. Mirrors the checker's `input_dim` used by `warn_model_output_dim`.
fn numeric_feature_count(col_types: &HashMap<String, String>, target: &str) -> usize {
    col_types
        .iter()
        .filter(|(name, ty)| name.as_str() != target && is_numeric_field_type(ty))
        .count()
}

/// Emit-time check for a leading per-column `Embedding` vocab list (issue #278).
///
/// The checker validates the length against the pipeline schema, but `emit rust`
/// knows the training source's column types too. When the model's first layer is
/// `Embedding(PerColumn(vs))` and the source exposes a column type map, a
/// `vs.len()` that differs from the numeric feature count (columns other than
/// the target) is reported before the generated program is compiled. Returns
/// `None` when the dimension is unknown or matches, leaving the generated
/// `assert_eq!` as the last-resort runtime guard.
fn embedding_vocab_emit_error(
    layers: &[LayerKind],
    target: &str,
    col_types: &HashMap<String, String>,
) -> Option<String> {
    let Some(LayerKind::Embedding {
        vocab: EmbeddingVocab::PerColumn(sizes),
        ..
    }) = layers.first()
    else {
        return None;
    };
    if col_types.is_empty() {
        return None;
    }
    let feature_count = numeric_feature_count(col_types, target);
    if sizes.len() == feature_count {
        return None;
    }
    Some(format!(
        "emit rust : the leading Embedding declares {} per-column vocab entr{} but the training data has {} feature column(s). Match the list length or use the shared form `Embedding(vocab, embed_dim)`.",
        sizes.len(),
        if sizes.len() == 1 { "y" } else { "ies" },
        feature_count
    ))
}

/// `model <Name> { ... }` → Burn nn module struct + new() + forward().
fn emit_dl_model_struct(name: &str, layers: &[LayerKind]) -> String {
    let specs = dl_layer_specs(layers);
    if specs.is_empty() {
        return String::new();
    }

    let mut out = String::new();
    out.push_str(&format!(
        "#[derive(Module, Debug)]\nstruct {}<B: Backend> {{\n",
        name
    ));
    for (i, spec) in specs.iter().enumerate() {
        match spec {
            DlLayer::Dense(units, _) => {
                out.push_str(&format!("    layer{i}: Linear<B>,  // Dense({units})\n"))
            }
            DlLayer::Conv1d(c, k, _) => {
                out.push_str(&format!("    conv{i}: Conv1d<B>,  // Conv1d({c}, {k})\n"))
            }
            DlLayer::Embedding(v, d, _) => out.push_str(&format!(
                "    embed{i}: Embedding<B>,  // Embedding({}, {d})\n    #[module(skip)]\n    embed_vocab{i}: Vec<usize>,\n",
                v.display()
            )),
        }
    }
    out.push_str("}\n\n");

    out.push_str(&format!(
        "impl<B: Backend> {name}<B> {{\n    fn new(device: &Device<B>, input_dim: usize) -> Self {{\n"
    ));
    // Per-column vocabularies need `input_dim` to replicate a shared vocab; the
    // generated module keeps the expanded per-column list alongside the single
    // combined embedding table (disjoint row ranges, one per column).
    for (i, spec) in specs.iter().enumerate() {
        if let DlLayer::Embedding(v, _, _) = spec {
            match v {
                EmbeddingVocab::Shared(size) => out.push_str(&format!(
                    "        let embed_vocab{i}: Vec<usize> = vec![{size}; input_dim];\n"
                )),
                EmbeddingVocab::PerColumn(sizes) => {
                    let list = sizes
                        .iter()
                        .map(|s| s.to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    out.push_str(&format!(
                        "        let embed_vocab{i}: Vec<usize> = vec![{list}];\n        assert_eq!(embed_vocab{i}.len(), input_dim, \"Embedding per-column vocab length must match the feature count\");\n"
                    ));
                }
            }
        }
    }
    out.push_str("        Self {\n");
    let mut cur = "input_dim".to_string();
    for (i, spec) in specs.iter().enumerate() {
        match spec {
            DlLayer::Dense(units, _) => {
                out.push_str(&format!(
                    "            layer{i}: LinearConfig::new({cur}, {units}).init(device),\n"
                ));
                cur = units.to_string();
            }
            DlLayer::Conv1d(c, k, _) => {
                out.push_str(&format!(
                    "            conv{i}: Conv1dConfig::new(1, {c}, {k}).with_padding(PaddingConfig1d::Same).init(device),\n"
                ));
                cur = format!("{c} * {cur}");
            }
            DlLayer::Embedding(_, d, _) => {
                out.push_str(&format!(
                    "            embed{i}: EmbeddingConfig::new(embed_vocab{i}.iter().sum::<usize>(), {d}).init(device),\n            embed_vocab{i},\n"
                ));
                cur = format!("{d} * {cur}");
            }
        }
    }
    out.push_str("        }\n    }\n\n");

    out.push_str("    fn forward(&self, x: Tensor<B, 2>) -> Tensor<B, 2> {\n");
    for (i, spec) in specs.iter().enumerate() {
        match spec {
            DlLayer::Dense(_, act) => {
                out.push_str(&format!("        let x = self.layer{i}.forward(x);\n"));
                emit_dl_act(&mut out, act);
            }
            DlLayer::Conv1d(_, _, act) => {
                out.push_str("        let [batch, len] = x.dims();\n");
                out.push_str(&format!(
                    "        let x = self.conv{i}.forward(x.reshape([batch, 1, len]));\n"
                ));
                out.push_str("        let [b, c, l] = x.dims();\n");
                out.push_str("        let x = x.reshape([b, c * l]);\n");
                emit_dl_act(&mut out, act);
            }
            DlLayer::Embedding(_, _, act) => {
                // Each column j uses its own row range in the combined table:
                // index = clamp(value, 0, vocab_j - 1) + offset_j.
                out.push_str("        let [_, len] = x.dims();\n");
                out.push_str(&format!("        let vocabs = &self.embed_vocab{i};\n"));
                out.push_str("        let mut offset = 0usize;\n");
                out.push_str(
                    "        let mut cols: Vec<Tensor<B, 2>> = Vec::with_capacity(len);\n",
                );
                out.push_str("        for (j, &v) in vocabs.iter().enumerate() {\n");
                out.push_str("            let idx = x.clone().narrow(1, j, 1).clamp(0.0, v.saturating_sub(1) as f32) + offset as f32;\n");
                out.push_str("            cols.push(idx);\n");
                out.push_str("            offset += v;\n");
                out.push_str("        }\n");
                out.push_str("        let idx = Tensor::cat(cols, 1).int();\n");
                out.push_str(&format!("        let x = self.embed{i}.forward(idx);\n"));
                out.push_str("        let [b, l, d] = x.dims();\n");
                out.push_str("        let x = x.reshape([b, l * d]);\n");
                emit_dl_act(&mut out, act);
            }
        }
    }
    out.push_str("        x\n    }\n}\n\n");

    out
}

fn emit_dl_act(out: &mut String, act: &str) {
    match act {
        "relu" => out.push_str("        let x = relu(x);\n"),
        "sigmoid" => out.push_str("        let x = sigmoid(x);\n"),
        "tanh" => out.push_str("        let x = tanh(x);\n"),
        "softmax" => out.push_str("        let x = softmax(x, 1);\n"),
        _ => {}
    }
}

/// Column → f32 tensor data extraction helper
/// (Polars DataFrame → (x_flat, y_flat, feature_count, feature_names)).
fn emit_extract_xy_fn() -> String {
    r#"/// Extracts numeric columns (excluding the target) as features and the target column as the label.
/// The feature names are returned so `predict()` can persist and later replay the
/// exact training feature order and standardization.
fn extract_xy(
    df: &DataFrame,
    target: &str,
) -> Result<(Vec<f32>, Vec<f32>, usize, Vec<String>), Box<dyn std::error::Error>> {
    let names = df.get_column_names();
    let mut features: Vec<String> = Vec::new();
    for name in names {
        if name.as_str() == target {
            continue;
        }
        if let Ok(col) = df.column(name.as_str()) {
            if matches!(
                col.dtype(),
                DataType::Float64
                    | DataType::Float32
                    | DataType::Int64
                    | DataType::Int32
                    | DataType::Int16
                    | DataType::Int8
                    | DataType::UInt64
                    | DataType::UInt32
                    | DataType::UInt16
                    | DataType::UInt8
            ) {
                features.push(name.to_string());
            }
        }
    }
    if features.is_empty() {
        return Err("학습 가능한 숫자형 특성 컬럼이 없습니다.".into());
    }
    let n = df.height();
    let mut xs = Vec::with_capacity(n * features.len());
    let mut ys = Vec::with_capacity(n);
    for i in 0..n {
        for f in &features {
            let v = df.column(f)?.get(i).unwrap_or(AnyValue::Float64(f64::NAN));
            xs.push(xz_anyvalue_f32(v));
        }
        let v = df.column(target)?.get(i).unwrap_or(AnyValue::Float64(f64::NAN));
        ys.push(xz_anyvalue_f32(v));
    }
    Ok((xs, ys, features.len(), features))
}

/// AnyValue → f32 (non-numeric is NaN).
fn xz_anyvalue_f32(v: AnyValue) -> f32 {
    match v {
        AnyValue::Float64(x) => x as f32,
        AnyValue::Float32(x) => x,
        AnyValue::Int64(x) => x as f32,
        AnyValue::Int32(x) => x as f32,
        AnyValue::Int16(x) => x as f32,
        AnyValue::Int8(x) => x as f32,
        AnyValue::UInt64(x) => x as f32,
        AnyValue::UInt32(x) => x as f32,
        AnyValue::UInt16(x) => x as f32,
        AnyValue::UInt8(x) => x as f32,
        _ => f32::NAN,
    }
}

/// Gathers rows by explicit index (the epoch-shuffled batch order), mirroring
/// `xazz-exec`'s `make_batch` over a shuffled index list so emitted training
/// reproduces the runtime batch order.
fn make_indexed_tensors(
    xs: &[f32],
    ys: &[f32],
    feature_count: usize,
    idx: &[usize],
    device: &Device<TrainBackend>,
) -> (Tensor<TrainBackend, 2>, Tensor<TrainBackend, 2>) {
    let b = idx.len();
    let mut xv = Vec::with_capacity(b * feature_count);
    let mut yv = Vec::with_capacity(b);
    for &i in idx {
        for j in 0..feature_count {
            xv.push(xs[i * feature_count + j]);
        }
        yv.push(ys[i]);
    }
    let x = Tensor::<TrainBackend, 2>::from_data(TensorData::new(xv, [b, feature_count]), device);
    let y = Tensor::<TrainBackend, 2>::from_data(TensorData::new(yv, [b, 1]), device);
    (x, y)
}
"#
    .to_string()
}

/// Emitted regression-metric helper used by the sweep emitter to select the best
/// combination by `metric:` (D3), mirroring `xazz-exec`'s `regression_metrics`.
fn emit_dl_metrics_fn() -> String {
    r#"/// Mean absolute error and R² over a prediction/target slice (D3 sweep metrics).
///
/// R² is `1 - SS_res / SS_tot`; zero-variance targets report `0.0` (undefined)
/// rather than NaN so sweep ranking stays well-defined.
fn xz_regression_metrics(preds: &[f32], targets: &[f32]) -> (f64, f64) {
    let n = preds.len().min(targets.len());
    if n == 0 {
        return (f64::NAN, f64::NAN);
    }
    let mut abs_sum = 0.0f64;
    let mut mean_t = 0.0f64;
    for i in 0..n {
        abs_sum += (preds[i] as f64 - targets[i] as f64).abs();
        mean_t += targets[i] as f64;
    }
    let mae = abs_sum / n as f64;
    mean_t /= n as f64;

    let mut ss_res = 0.0f64;
    let mut ss_tot = 0.0f64;
    for i in 0..n {
        let p = preds[i] as f64;
        let t = targets[i] as f64;
        ss_res += (t - p).powi(2);
        ss_tot += (t - mean_t).powi(2);
    }
    let r2 = if ss_tot > 0.0 {
        1.0 - ss_res / ss_tot
    } else {
        0.0
    };
    (mae, r2)
}
"#
    .to_string()
}

/// Emitted contiguous-range batch slicer used by the sweep path for validation
/// and full-set evaluation (training batches use the indexed helper). Kept
/// sweep-only so non-sweep programs do not carry an unused helper.
fn emit_make_both_tensors_fn() -> String {
    r#"/// Slices a contiguous row range into (feature tensor, label tensor).
fn make_both_tensors(
    xs: &[f32],
    ys: &[f32],
    feature_count: usize,
    start: usize,
    end: usize,
    device: &Device<TrainBackend>,
) -> (Tensor<TrainBackend, 2>, Tensor<TrainBackend, 2>) {
    let b = end - start;
    let mut xv = Vec::with_capacity(b * feature_count);
    let mut yv = Vec::with_capacity(b);
    for i in start..end {
        for j in 0..feature_count {
            xv.push(xs[i * feature_count + j]);
        }
        yv.push(ys[i]);
    }
    let x = Tensor::<TrainBackend, 2>::from_data(TensorData::new(xv, [b, feature_count]), device);
    let y = Tensor::<TrainBackend, 2>::from_data(TensorData::new(yv, [b, 1]), device);
    (x, y)
}
"#
    .to_string()
}

/// Emitted sweep-result row + comparator used by the sweep emitter to order and
/// filter the reported combinations by `sort:`/`tiebreak:`/`top:` (D3), mirroring
/// `xazz-exec`'s `SweepReport::compare`.
fn emit_dl_sweep_helpers_fn() -> String {
    r#"/// A single hyperparameter-sweep result (D3), used for report ordering.
#[derive(Clone)]
struct XzSweepRow {
    epochs: usize,
    lr: f64,
    batch_size: usize,
    score: f64,
    final_train_loss: f64,
    final_val_loss: Option<f64>,
    /// Split-preferred MAE (validation when a split is set, else training) — D3.
    mae: f64,
    /// Split-preferred R² (validation when a split is set, else training) — D3.
    r2: f64,
    metric_value: f64,
    selected: bool,
}

/// Compares two rows on one sweep axis (D3); `metric` is a pseudo-axis handled
/// by the caller, so it compares equal here.
fn xz_sweep_axis(ax: &str, a: &XzSweepRow, b: &XzSweepRow) -> std::cmp::Ordering {
    match ax {
        "epochs" => a.epochs.cmp(&b.epochs),
        "lr" => a.lr.partial_cmp(&b.lr).unwrap_or(std::cmp::Ordering::Equal),
        "batch" => a.batch_size.cmp(&b.batch_size),
        _ => std::cmp::Ordering::Equal,
    }
}

/// Orders sweep rows by `sort` then the `tiebreak` axes (D3). `metric` sorts
/// best-first (ascending score); axis sorts ascend. Explicit tiebreak axes are
/// tried first (deduped, excluding the sort axis), then the canonical remaining
/// axes — mirroring `SweepReport::compare`.
fn xz_sweep_compare(
    a: &XzSweepRow,
    b: &XzSweepRow,
    sort: &str,
    tiebreak: &[&str],
) -> std::cmp::Ordering {
    let primary = if sort == "metric" {
        a.score.partial_cmp(&b.score).unwrap_or(std::cmp::Ordering::Equal)
    } else {
        xz_sweep_axis(sort, a, b)
    };
    let mut fallback: Vec<&str> = Vec::with_capacity(3);
    for &t in tiebreak {
        if t != "metric" && t != sort && !fallback.contains(&t) {
            fallback.push(t);
        }
    }
    for ax in ["epochs", "lr", "batch"] {
        if ax != sort && !fallback.contains(&ax) {
            fallback.push(ax);
        }
    }
    let mut ord = primary;
    for ax in fallback {
        ord = ord.then_with(|| xz_sweep_axis(ax, a, b));
    }
    ord
}
"#
    .to_string()
}

/// `run <src> |> train(<Model>, ...)` → main() training code block.
fn emit_dl_train_call(
    source_var: &str,
    model_name: &str,
    config: &TrainConfig,
    embedding_input: bool,
) -> String {
    let target = &config.target;
    let epochs = config.epochs.max(1);
    let lr = config.learning_rate;
    // The default batch size is resolved at runtime as
    // `train_n.min(DEFAULT_BATCH_SIZE)` to match `xazz-exec`; an explicit
    // `batch:` is honored verbatim.
    let batch_expr = match config.batch_size {
        Some(b) => format!("{b}"),
        None => format!("train_n.min({DEFAULT_BATCH_SIZE})"),
    };
    // TODO(#162): emit parity for `split: stratified|random` and `time_column:`.
    // The runtime draws these splits in `xazz-exec::dl::select_split_indices`;
    // the standalone emitter still emits the sequential tail split.
    let val_split = config
        .validation_split
        .unwrap_or(0.0)
        .clamp(0.0, MAX_VALIDATION_SPLIT);
    // Early stopping is only meaningful with a validation split; `0` disables it,
    // mirroring `xazz-exec`'s `early_stopping_patience.filter(|p| *p > 0)`.
    let patience_expr = match config.early_stopping_patience {
        Some(p) if p > 0 => format!("Some({p})"),
        _ => "None".to_string(),
    };

    // Embedding-first models consume raw category indices; skip z-score normalization.
    let xs_norm = if embedding_input {
        r#"        // Embedding input: keep raw category indices (no z-score standardization)
        let xs: Vec<f32> = xs
            .iter()
            .map(|&v| if v.is_finite() { v } else { 0.0 })
            .collect();"#
            .to_string()
    } else {
        r#"        let xs: Vec<f32> = xs
            .iter()
            .enumerate()
            .map(|(idx, v)| {
                let col = idx % feature_count;
                let v = v as f64;
                let v = if !v.is_finite() { fmean[col] } else { v };
                ((v - fmean[col]) / fstd[col]) as f32
            })
            .collect();"#
            .to_string()
    };

    if config.is_sweep() {
        return emit_dl_sweep_call(source_var, model_name, config, &xs_norm, val_split);
    }

    // Validation-loss tracking + early stopping are emitted only when a
    // validation split is present: a program without one must not reference the
    // `make_both_tensors` helper, which stays off its generated code (same
    // unused-helper policy as the sweep-only helpers).
    let has_validation = val_split > 0.0;
    let split_setup = if has_validation {
        format!(
            r#"        // Validation split drives per-epoch val_loss + early stopping (D3),
        // mirroring xazz-exec's single-run training loop.
        let val_n = (n as f64 * {val_split}) as usize;
        let train_n = n - val_n;
        let patience: Option<usize> = {patience_expr};
        let mut best_val_loss = f64::INFINITY;
        let mut best_epoch: usize = 0;
        let mut epochs_no_improve = 0usize;"#
        )
    } else {
        "        let train_n = n;".to_string()
    };
    let epoch_tail = if has_validation {
        format!(
            r#"            // Validation loss + early stopping (D3): track the best val_loss
            // and count epochs without improvement, matching xazz-exec.
            let mut final_val_loss: Option<f64> = None;
            if val_n > 0 {{
                let (x, y) = make_both_tensors(&xs, &ys, feature_count, train_n, n, &device);
                let vout = model.forward(x);
                let vloss = ((vout - y).powf_scalar(2.0)).mean();
                final_val_loss = vloss.into_data().to_vec::<f32>().map(|v| v[0] as f64).ok();
            }}
            if let Some(v) = final_val_loss {{
                if v < best_val_loss {{
                    best_val_loss = v;
                    best_epoch = epoch + 1;
                    epochs_no_improve = 0;
                }} else {{
                    epochs_no_improve += 1;
                }}
            }}
            let val_line = final_val_loss
                .map(|v| format!("  val_loss = {{v:.6}}"))
                .unwrap_or_default();
            println!(
                "[Epoch {{epoch:>3}}/{{}}]  train_loss = {{:.6}}{{}}",
                {epochs}, train_loss, val_line
            );
            if let Some(p) = patience {{
                if val_n > 0 && epochs_no_improve >= p {{
                    println!(
                        "[xazz] early stop: no val_loss improvement for {{}} epoch(s); best epoch {{}} (val_loss = {{:.6}})",
                        p, best_epoch, best_val_loss
                    );
                    break;
                }}
            }}"#
        )
    } else {
        format!(
            r#"            println!(
                "[Epoch {{epoch:>3}}/{{}}]  train_loss = {{:.6}}",
                {epochs}, train_loss
            );"#
        )
    };

    format!(
        r#"    // ── Deep Learning: run {source_var} |> train({model_name}, target: "{target}") ──────
    {{
        let (xs, ys, feature_count, feature_names) = extract_xy(&{source_var}, "{target}")?;
        let n = ys.len();
        if n == 0 {{
            return Err("학습 데이터가 비어 있습니다.".into());
        }}

        // NaN → mean imputation + standardization (per-feature z-score)
        let mut fmean = vec![0f64; feature_count];
        let mut fstd = vec![1f64; feature_count];
        for j in 0..feature_count {{
            let (mut s, mut c) = (0f64, 0usize);
            for i in 0..n {{
                let v = xs[i * feature_count + j] as f64;
                if v.is_finite() {{ s += v; c += 1; }}
            }}
            fmean[j] = if c > 0 {{ s / c as f64 }} else {{ 0.0 }};
        }}
        for j in 0..feature_count {{
            let (mut s, mut c) = (0f64, 0usize);
            for i in 0..n {{
                let d = xs[i * feature_count + j] as f64 - fmean[j];
                if d.is_finite() {{ s += d * d; c += 1; }}
            }}
            fstd[j] = if c > 1 {{ (s / (c - 1) as f64).max(1e-8).sqrt() }} else {{ 1.0 }};
        }}
{xs_norm}
        let tmean: f64 = {{
            let (mut s, mut c) = (0f64, 0usize);
            for &t in &ys {{ if t.is_finite() {{ s += t as f64; c += 1; }} }}
            if c > 0 {{ s / c as f64 }} else {{ 0.0 }}
        }};
        let ys: Vec<f32> = ys
            .iter()
            .map(|&t| if t.is_finite() {{ t as f32 }} else {{ tmean as f32 }})
            .collect();

        let device: Device<TrainBackend> = Default::default();
        let mut model = {model_name}::<TrainBackend>::new(&device, feature_count);
        let mut optim = AdamConfig::new().init::<TrainBackend, _>();

{split_setup}
        // Batch size for the epoch loop: explicit `batch:` or `train_n.min(256)`
        // (mirrors xazz-exec's default). `.max(1)` guards a degenerate 0.
        let batch_size: usize = ({batch_expr}).max(1);
        for epoch in 0..{epochs} {{
            // Deterministic epoch shuffle (same LCG as xazz-exec) so emitted
            // training reproduces the runtime batch order.
            let mut order: Vec<usize> = (0..train_n).collect();
            let mut seed = epoch as u64 + 1;
            for i in (1..order.len()).rev() {{
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let j = (seed >> 33) as usize % (i + 1);
                order.swap(i, j);
            }}
            let mut loss_sum = 0f32;
            let mut steps = 0usize;
            for chunk in order.chunks(batch_size) {{
                let (x, y) = make_indexed_tensors(&xs, &ys, feature_count, chunk, &device);
                let out = model.forward(x);
                let loss = ((out - y).powf_scalar(2.0)).mean();
                let lv = loss.clone().into_data().to_vec::<f32>().unwrap_or_default()[0];
                let grads = loss.backward();
                let grads = GradientsParams::from_grads(grads, &model);
                model = optim.step({lr}, model, grads);
                loss_sum += lv;
                steps += 1;
            }}
            let train_loss = if steps > 0 {{ loss_sum / steps as f32 }} else {{ f32::NAN }};
{epoch_tail}
        }}

        let valid = model.valid();
        let recorder = PrettyJsonFileRecorder::<FullPrecisionSettings>::new();
        std::fs::create_dir_all("checkpoints")?;
        valid.save_file(&format!("checkpoints/{model_name}"), &recorder)?;
        println!("[xazz] ✅ 체크포인트 저장 → checkpoints/{model_name}.json");

        // Persist the feature order + z-score statistics predict() must replay
        // so standalone emitted code reproduces the training preprocessing.
        let stats = serde_json::json!({{
            "feature_names": feature_names,
            "fmean": fmean,
            "fstd": fstd,
        }});
        std::fs::write(
            &format!("checkpoints/{model_name}.stats.json"),
            serde_json::to_string_pretty(&stats)?,
        )?;
    }}
"#
    )
}

/// A model variable bound by `v <var> = ... |> train(<Model>, ...)`.
struct ModelBinding<'a> {
    model_name: &'a str,
    config: &'a TrainConfig,
    /// Whether the model starts with an `Embedding` layer (raw category input).
    embedding_input: bool,
}

/// Resolves the trained-model variable referenced by `predict(model_var, ...)`
/// to the model declaration and training config that produced it.
fn find_model_binding<'a>(program: &'a Program, var: &str) -> Option<ModelBinding<'a>> {
    for stmt in &program.stmts {
        if let Stmt::VarDecl { var_name, ops, .. } = stmt
            && var_name == var
        {
            for op in ops {
                if let PipelineOp::Train { model_name, config } = op {
                    let embedding_input = program.stmts.iter().any(|s| {
                        matches!(s, Stmt::ModelDecl { name, layers }
                            if name == model_name
                                && matches!(layers.first(), Some(LayerKind::Embedding { .. })))
                    });
                    return Some(ModelBinding {
                        model_name,
                        config,
                        embedding_input,
                    });
                }
            }
        }
    }
    None
}

/// `data |> predict(<model_var>, as: "col")` → eager inference block that loads
/// the checkpoint + normalization sidecar written by the training emit, rebuilds
/// the model, runs the forward pass, and appends the prediction column.
fn emit_dl_predict_call(
    frame_var: &str,
    model_name: &str,
    target: &str,
    as_col: Option<&str>,
    embedding_input: bool,
) -> String {
    let out_col = as_col
        .map(str::to_string)
        .unwrap_or_else(|| format!("{target}_pred"));
    let raw_input = if embedding_input { "true" } else { "false" };

    format!(
        r#"    // ── Deep Learning (predict): {frame_var} |> predict({model_name}, as: "{out_col}") ──────
    let {frame_var} = {{
        let stats_raw = std::fs::read_to_string("checkpoints/{model_name}.stats.json")?;
        let stats: serde_json::Value = serde_json::from_str(&stats_raw)?;
        let fmean: Vec<f64> = stats["fmean"]
            .as_array()
            .map(|a| a.iter().map(|v| v.as_f64().unwrap_or(0.0)).collect())
            .unwrap_or_default();
        let fstd: Vec<f64> = stats["fstd"]
            .as_array()
            .map(|a| a.iter().map(|v| v.as_f64().filter(|s| *s != 0.0).unwrap_or(1.0)).collect())
            .unwrap_or_default();
        let feature_names: Vec<String> = stats["feature_names"]
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        let feature_count = feature_names.len();
        if feature_count == 0 {{
            return Err("모델에 특성 정보가 없습니다. 먼저 train()으로 학습하세요.".into());
        }}
        let n = {frame_var}.height();
        if n == 0 {{
            return Err("예측할 데이터가 비어 있습니다.".into());
        }}

        // Same preprocessing as training: feature order from the stats sidecar,
        // z-score for dense models, raw category indices for Embedding-first models.
        let raw_input = {raw_input};
        let mut xs: Vec<f32> = Vec::with_capacity(n * feature_count);
        for i in 0..n {{
            for (j, name) in feature_names.iter().enumerate() {{
                let col = {frame_var}.column(name.as_str())?;
                let v = xz_anyvalue_f32(col.get(i).unwrap_or(AnyValue::Float64(f64::NAN))) as f64;
                if raw_input {{
                    xs.push(if v.is_finite() {{ v as f32 }} else {{ 0.0 }});
                }} else {{
                    let mean = fmean.get(j).copied().unwrap_or(0.0);
                    let std = fstd.get(j).copied().unwrap_or(1.0);
                    let v = if v.is_finite() {{ v }} else {{ mean }};
                    xs.push(((v - mean) / std) as f32);
                }}
            }}
        }}

        let device: Device<TrainBackend> = Default::default();
        let recorder = PrettyJsonFileRecorder::<FullPrecisionSettings>::new();
        let template = {model_name}::<TrainBackend>::new(&device, feature_count);
        let model = template
            .load_file("checkpoints/{model_name}.json", &recorder, &device)
            .map_err(|e| format!("체크포인트 로드 실패: {{e}}"))?;
        let x = Tensor::<TrainBackend, 2>::from_data(TensorData::new(xs, [n, feature_count]), &device);
        let preds = model.forward(x).into_data().to_vec::<f32>().unwrap_or_default();
        let mut out = {frame_var}.clone();
        out.with_column(Column::new(
            "{out_col}".into(),
            preds.into_iter().map(|v| v as f64).collect::<Vec<f64>>(),
        ))?;
        out
    }};
"#
    )
}

/// `run <src> |> train(<Model>, epochs: [..], lr: [..], ...)` → grid-search code block.
///
/// Emits the same normalization preamble as the single-run path, then a loop over
/// the cartesian-product combinations. Each combo is scored on the training (and,
/// when `validation_split` is set, validation) split by the
/// [`TrainConfig::sweep_metric`] (`mse`/`mae`/`r2`), early stopping is applied on
/// the validation loss, and the best-scoring combo is reported.
fn emit_dl_sweep_call(
    source_var: &str,
    model_name: &str,
    config: &TrainConfig,
    xs_norm: &str,
    val_split: f64,
) -> String {
    let target = &config.target;
    let combos = config.expand_sweep();
    // Batch size is carried as `Option<usize>` and resolved at runtime to
    // `train_n.min(DEFAULT_BATCH_SIZE)` when `batch:` is omitted, matching
    // `xazz-exec`'s sweep default.
    let combo_list = combos
        .iter()
        .map(|c| {
            let bs = match c.batch_size {
                Some(b) => format!("Some({b})"),
                None => "None".to_string(),
            };
            format!("({}, {:.10}f64, {})", c.epochs, c.learning_rate, bs)
        })
        .collect::<Vec<_>>()
        .join(", ");
    let metric_id = config.sweep_metric.id();
    let sort_id = config.sweep_sort.id();
    let tiebreak_list = config
        .sweep_tiebreak
        .iter()
        .map(|t| format!("\"{}\"", t.id()))
        .collect::<Vec<_>>()
        .join(", ");
    let top_expr = match config.sweep_top {
        Some(n) => format!("Some({})", n.max(1)),
        None => "None".to_string(),
    };
    let patience_expr = match config.early_stopping_patience {
        Some(p) if p > 0 => format!("Some({p})"),
        _ => "None".to_string(),
    };

    format!(
        r#"    // ── Deep Learning (sweep): run {source_var} |> train({model_name}, target: "{target}") ──────
    {{
        let (xs, ys, feature_count, _feature_names) = extract_xy(&{source_var}, "{target}")?;
        let n = ys.len();
        if n == 0 {{
            return Err("학습 데이터가 비어 있습니다.".into());
        }}

        // NaN → mean imputation + standardization (per-feature z-score)
        let mut fmean = vec![0f64; feature_count];
        let mut fstd = vec![1f64; feature_count];
        for j in 0..feature_count {{
            let (mut s, mut c) = (0f64, 0usize);
            for i in 0..n {{
                let v = xs[i * feature_count + j] as f64;
                if v.is_finite() {{ s += v; c += 1; }}
            }}
            fmean[j] = if c > 0 {{ s / c as f64 }} else {{ 0.0 }};
        }}
        for j in 0..feature_count {{
            let (mut s, mut c) = (0f64, 0usize);
            for i in 0..n {{
                let d = xs[i * feature_count + j] as f64 - fmean[j];
                if d.is_finite() {{ s += d * d; c += 1; }}
            }}
            fstd[j] = if c > 1 {{ (s / (c - 1) as f64).max(1e-8).sqrt() }} else {{ 1.0 }};
        }}
{xs_norm}
        let tmean: f64 = {{
            let (mut s, mut c) = (0f64, 0usize);
            for &t in &ys {{ if t.is_finite() {{ s += t as f64; c += 1; }} }}
            if c > 0 {{ s / c as f64 }} else {{ 0.0 }}
        }};
        let ys: Vec<f32> = ys
            .iter()
            .map(|&t| if t.is_finite() {{ t as f32 }} else {{ tmean as f32 }})
            .collect();

        // Validation split drives metric selection + early stopping (D3).
        let val_n = (n as f64 * {val_split}) as usize;
        let train_n = n - val_n;

        let combos: Vec<(usize, f64, Option<usize>)> = vec![{combo_list}];
        let metric = "{metric_id}";
        let patience: Option<usize> = {patience_expr};
        let mut rows: Vec<XzSweepRow> = Vec::new();
        for (epochs, lr, batch_opt) in combos {{
            // Explicit `batch:` or `train_n.min(256)` — mirrors xazz-exec.
            let batch_size = batch_opt.unwrap_or(train_n.min({DEFAULT_BATCH_SIZE})).max(1);
            let device: Device<TrainBackend> = Default::default();
            let mut model = {model_name}::<TrainBackend>::new(&device, feature_count);
            let mut optim = AdamConfig::new().init::<TrainBackend, _>();
            let mut final_train_loss = f64::NAN;
            let mut final_val_loss: Option<f64> = None;
            let mut best_val_loss = f64::INFINITY;
            let mut epochs_no_improve = 0usize;
            for epoch in 0..epochs {{
                // Deterministic epoch shuffle (same LCG as xazz-exec) so emitted
                // training reproduces the runtime batch order.
                let mut order: Vec<usize> = (0..train_n).collect();
                let mut seed = epoch as u64 + 1;
                for i in (1..order.len()).rev() {{
                    seed = seed
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    let j = (seed >> 33) as usize % (i + 1);
                    order.swap(i, j);
                }}
                let mut loss_sum = 0f32;
                let mut steps = 0usize;
                for chunk in order.chunks(batch_size) {{
                    let (x, y) = make_indexed_tensors(&xs, &ys, feature_count, chunk, &device);
                    let out = model.forward(x);
                    let loss = ((out - y).powf_scalar(2.0)).mean();
                    let lv = loss.clone().into_data().to_vec::<f32>().unwrap_or_default()[0];
                    let grads = loss.backward();
                    let grads = GradientsParams::from_grads(grads, &model);
                    model = optim.step(lr, model, grads);
                    loss_sum += lv;
                    steps += 1;
                }}
                final_train_loss = if steps > 0 {{ (loss_sum / steps as f32) as f64 }} else {{ f64::NAN }};

                // Validation loss for MSE selection / early stopping (D3).
                if val_n > 0 {{
                    let (x, y) = make_both_tensors(&xs, &ys, feature_count, train_n, n, &device);
                    let vout = model.forward(x);
                    let vloss = ((vout - y).powf_scalar(2.0)).mean();
                    final_val_loss = vloss.into_data().to_vec::<f32>().map(|v| v[0] as f64).ok();
                }}
                if let Some(v) = final_val_loss {{
                    if v < best_val_loss {{
                        best_val_loss = v;
                        epochs_no_improve = 0;
                    }} else {{
                        epochs_no_improve += 1;
                    }}
                }}
                let val_line = final_val_loss
                    .map(|v| format!("  val_loss = {{v:.6}}"))
                    .unwrap_or_default();
                println!(
                    "[Epoch {{epoch:>3}}/{{}}]  train_loss = {{:.6}}{{}}",
                    epochs, final_train_loss, val_line
                );
                if let Some(p) = patience {{
                    if val_n > 0 && epochs_no_improve >= p {{
                        println!(
                            "[xazz] early stop (epochs={{}} lr={{}} batch={{}}): no val_loss improvement for {{}} epoch(s)",
                            epochs, lr, batch_size, p
                        );
                        break;
                    }}
                }}
            }}

            // Full-set regression metrics for metric-based selection (D3).
            let (xall, _) = make_both_tensors(&xs, &ys, feature_count, 0, n, &device);
            let preds = model.forward(xall).into_data().to_vec::<f32>().unwrap_or_default();
            let (train_mae, train_r2, val_mae, val_r2) = if preds.len() == n {{
                let (train_mae, train_r2) = xz_regression_metrics(&preds[..train_n], &ys[..train_n]);
                if val_n > 0 {{
                    let (val_mae, val_r2) = xz_regression_metrics(&preds[train_n..], &ys[train_n..]);
                    (train_mae, train_r2, val_mae, val_r2)
                }} else {{
                    (train_mae, train_r2, f64::NAN, f64::NAN)
                }}
            }} else {{
                (f64::NAN, f64::NAN, f64::NAN, f64::NAN)
            }};
            let score = match metric {{
                "mae" => if val_n > 0 {{ val_mae }} else {{ train_mae }},
                "r2" => -if val_n > 0 {{ val_r2 }} else {{ train_r2 }},
                _ => final_val_loss.unwrap_or(final_train_loss),
            }};
            let score = if score.is_finite() {{ score }} else {{ f64::INFINITY }};
            let metric_value = match metric {{
                "mae" => if val_n > 0 {{ val_mae }} else {{ train_mae }},
                "r2" => if val_n > 0 {{ val_r2 }} else {{ train_r2 }},
                _ => final_val_loss.unwrap_or(final_train_loss),
            }};
            // Split-preferred MAE/R² columns for the sweep table (D3).
            let mae = if val_n > 0 {{ val_mae }} else {{ train_mae }};
            let r2 = if val_n > 0 {{ val_r2 }} else {{ train_r2 }};

            let valid = model.valid();
            let recorder = PrettyJsonFileRecorder::<FullPrecisionSettings>::new();
            std::fs::create_dir_all("checkpoints")?;
            valid.save_file(
                &format!("checkpoints/{model_name}_{{}}_{{}}_{{}}", epochs, lr, batch_size),
                &recorder,
            )?;
            println!(
                "[xazz] combo epochs={{}} lr={{}} batch={{}} score={{:.6}}",
                epochs, lr, batch_size, score
            );
            rows.push(XzSweepRow {{
                epochs,
                lr,
                batch_size,
                score,
                final_train_loss,
                final_val_loss,
                mae,
                r2,
                metric_value,
                selected: false,
            }});
        }}
        if rows.is_empty() {{
            return Err("하이퍼파라미터 스윕 조합이 없습니다.".into());
        }}

        // The winner is the first minimum by metric, independent of sort/top (D3).
        let mut best_pos = 0usize;
        for i in 1..rows.len() {{
            if rows[i].score < rows[best_pos].score {{
                best_pos = i;
            }}
        }}
        rows[best_pos].selected = true;

        // `top:` keeps only the N best-by-metric combinations (the winner is
        // best-by-metric, so it is always retained).
        let top: Option<usize> = {top_expr};
        if let Some(top) = top {{
            if top < rows.len() {{
                let mut order: Vec<usize> = (0..rows.len()).collect();
                order.sort_by(|&a, &b| {{
                    rows[a]
                        .score
                        .partial_cmp(&rows[b].score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                }});
                order.truncate(top);
                rows = order.into_iter().map(|i| rows[i].clone()).collect();
            }}
        }}

        // `sort:`/`tiebreak:` order the reported table (D3).
        let sort = "{sort_id}";
        let tiebreak: Vec<&str> = vec![{tiebreak_list}];
        rows.sort_by(|a, b| xz_sweep_compare(a, b, sort, &tiebreak));

        println!("{{}}", "─".repeat(60));
        println!(
            "[xazz] sweep report ({{}} combos, metric: {{}}, sort: {{}})",
            rows.len(),
            metric,
            sort
        );
        println!(
            "  {{:>3}}  {{:>6}}  {{:>7}}  {{:>10}}  {{:>12}}  {{:>12}}  {{:>12}}  {{:>10}}  {{:>10}}",
            "no", "epochs", "batch", "lr", "val loss", "train loss", "MAE", "R²", "metric"
        );
        for (i, r) in rows.iter().enumerate() {{
            let val = r
                .final_val_loss
                .map(|v| format!("{{v:.6}}"))
                .unwrap_or_else(|| "-".to_string());
            let mae = if r.mae.is_finite() {{
                format!("{{:.6}}", r.mae)
            }} else {{
                "-".to_string()
            }};
            let r2 = if r.r2.is_finite() {{
                format!("{{:.6}}", r.r2)
            }} else {{
                "-".to_string()
            }};
            let mark = if r.selected {{ " ★" }} else {{ "" }};
            println!(
                "  {{:>3}}  {{:>6}}  {{:>7}}  {{:>10.6}}  {{:>12}}  {{:>12.6}}  {{:>12}}  {{:>10}}  {{:>10.6}}{{}}",
                i, r.epochs, r.batch_size, r.lr, val, r.final_train_loss, mae, r2, r.metric_value, mark
            );
        }}
        if let Some(best) = rows.iter().find(|r| r.selected) {{
            println!(
                "[xazz] ✅ best combo: epochs={{}} lr={{}} batch={{}} score={{:.6}}",
                best.epochs, best.lr, best.batch_size, best.score
            );
        }}
    }}
"#
    )
}

// ─────────────────────────────────────────────────────────────────────────────
// ── schema-based column name validation ────────────────────────────────────────
// ─────────────────────────────────────────────────────────────────────────────

fn validate_op_columns(
    op: &PipelineOp,
    col_types: &HashMap<String, String>,
    var_col_types: &HashMap<String, HashMap<String, String>>,
    source_path: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    // internal helper that checks a column name against the schema
    let check_col = |col_name: &str| -> Result<(), Box<dyn std::error::Error>> {
        if !col_types.contains_key(col_name) {
            let available: Vec<&str> = col_types.keys().map(String::as_str).collect();
            let suggestion = find_closest_col(col_name, &available).unwrap_or(col_name);
            return Err(format!(
                "[SchemaError] at {}\n\
                 ─────────────────────────────────────────────\n\
                 Cause   : 선언되지 않은 컬럼이 있습니다.\n\
                 Detail  : column '{}' not found in schema\n\
                 Available: {}\n\
                 → Did you mean: col(\"{}\")",
                source_path,
                col_name,
                available.join(", "),
                suggestion
            )
            .into());
        }
        Ok(())
    };

    match op {
        PipelineOp::Filter(expr) => {
            validate_expr_columns(expr, col_types, source_path)?;
        }
        PipelineOp::Select(cols) => {
            for col_name in cols {
                check_col(col_name.as_str())?;
            }
        }
        // operators without a column argument
        PipelineOp::Count(None) => {}
        PipelineOp::Take(_) => {}
        PipelineOp::Sample { .. } => {}

        // operators with a string column argument — all schema-validated
        PipelineOp::Count(Some(col))
        | PipelineOp::GroupBy(col)
        | PipelineOp::Sum(col)
        | PipelineOp::Mean(col)
        | PipelineOp::Min(col)
        | PipelineOp::Max(col)
        | PipelineOp::Median(col)
        | PipelineOp::Variance(col)
        | PipelineOp::Std(col)
        | PipelineOp::Skew(col)
        | PipelineOp::Kurtosis(col)
        | PipelineOp::DropNull(col) => {
            check_col(col.as_str())?;
        }
        PipelineOp::Quantile { col, .. } => {
            check_col(col.as_str())?;
        }
        PipelineOp::Corr { a, b } => {
            check_col(a.as_str())?;
            check_col(b.as_str())?;
        }
        PipelineOp::Histogram { col, .. } => {
            check_col(col.as_str())?;
        }
        PipelineOp::OutlierIqr { col, .. } => {
            check_col(col.as_str())?;
        }
        PipelineOp::Scale { col, .. } => {
            check_col(col.as_str())?;
        }
        PipelineOp::Agg(specs) => {
            for spec in specs {
                check_col(spec.col.as_str())?;
            }
        }
        PipelineOp::OrderBy { col, .. } => {
            check_col(col.as_str())?;
        }
        PipelineOp::FillNull { col, .. } => {
            check_col(col.as_str())?;
        }

        // join: validate left_on/right_on columns + check other variable exists
        PipelineOp::Join {
            other,
            left_on,
            right_on,
            ..
        } => {
            // left_on keys: validate against current schema
            for key in left_on.iter().chain(right_on.iter()) {
                check_col(key.as_str())?;
            }
            // check other variable exists
            if !var_col_types.contains_key(other.as_str()) {
                return Err(format!(
                    "[SchemaError] at {}\n\
                     join() 의 대상 변수 '{}' 가 아직 선언되지 않았습니다.\n\
                     → join() 대상 변수를 먼저 파이프라인에서 선언하세요.",
                    source_path, other
                )
                .into());
            }
        }

        // rename: validate column exists
        PipelineOp::Rename { old_name, .. } => {
            check_col(old_name.as_str())?;
        }

        // replace: validate column exists
        PipelineOp::Replace { col, .. } => {
            check_col(col.as_str())?;
        }

        // withColumn: name is a new column so skip schema validation; validate only columns in expr
        PipelineOp::WithColumn { expr, .. } => {
            validate_expr_columns(expr, col_types, source_path)?;
        }

        // Chart: runtime only (skip validation)
        PipelineOp::Chart(_) => {}

        // Cast: columns are guaranteed by the DSL author (skip validation)
        PipelineOp::Cast { .. } => {}

        // v0.5 deep-learning operators: model variables validated at runtime (skip validation)
        PipelineOp::Train { .. } => {}
        PipelineOp::Predict { .. } => {}

        // v0.6 withDp: no column argument — argument ranges validated by the parser (skip validation)
        PipelineOp::WithDp(_) => {}

        // v0.3.2 save: path/format validated by the parser (skip validation)
        PipelineOp::Save { .. } => {}
    }
    Ok(())
}

fn validate_expr_columns(
    expr: &Expr,
    col_types: &HashMap<String, String>,
    source_path: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    match expr {
        Expr::Ident(col_name) => {
            if !col_types.contains_key(col_name.as_str()) {
                let available: Vec<&str> = col_types.keys().map(String::as_str).collect();
                let suggestion = find_closest_col(col_name, &available).unwrap_or(col_name);
                return Err(format!(
                    "[SchemaError] at {}\n\
                     ─────────────────────────────────────────────\n\
                     Cause   : filter()/withColumn() 에 선언되지 않은 컬럼이 있습니다.\n\
                     Detail  : column '{}' not found in schema\n\
                     Available: {}\n\
                     → Did you mean: col(\"{}\")",
                    source_path,
                    col_name,
                    available.join(", "),
                    suggestion
                )
                .into());
            }
            Ok(())
        }
        Expr::BinOp { lhs, rhs, .. } => {
            validate_expr_columns(lhs, col_types, source_path)?;
            if matches!(rhs.as_ref(), Expr::Ident(_)) {
                validate_expr_columns(rhs, col_types, source_path)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ── type-aware Polars expression generation ──────────────────────────────────────
// ─────────────────────────────────────────────────────────────────────────────

fn to_typed_polars_expr(expr: &Expr, col_types: &HashMap<String, String>) -> String {
    crate::polars_text::expr_to_polars(expr, Some(col_types))
}

// ─────────────────────────────────────────────────────────────────────────────
// ── typo hint: edit-distance-based column name suggestion ───────────────────────
// ─────────────────────────────────────────────────────────────────────────────

fn find_closest_col<'a>(name: &str, candidates: &[&'a str]) -> Option<&'a str> {
    candidates
        .iter()
        .min_by_key(|&&c| edit_distance(name, c))
        .copied()
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (m, n) = (a.len(), b.len());
    let mut dp = vec![vec![0usize; n + 1]; m + 1];
    for (i, row) in dp.iter_mut().enumerate().take(m + 1) {
        row[0] = i;
    }
    for (j, cell) in dp[0].iter_mut().enumerate().take(n + 1) {
        *cell = j;
    }
    for i in 1..=m {
        for j in 1..=n {
            dp[i][j] = if a[i - 1] == b[j - 1] {
                dp[i - 1][j - 1]
            } else {
                1 + dp[i - 1][j].min(dp[i][j - 1]).min(dp[i - 1][j - 1])
            };
        }
    }
    dp[m][n]
}

// ─────────────────────────────────────────────────────────────────────────────
// ── CSV loader helper function source included in generated files ──────────────
// ─────────────────────────────────────────────────────────────────────────────

fn emit_csv_loader_fn() -> String {
    r#"/// EUC-KR(CP949) auto-detecting CSV loader
/// Tries UTF-8 first, falls back to EUC-KR decoding (for Korean public data)
fn load_csv(
    file_path: &str,
    has_header: bool,
    separator: Option<u8>,
) -> Result<DataFrame, Box<dyn std::error::Error>> {
    let raw_bytes = std::fs::read(file_path)?;

    // Try UTF-8 directly, fall back to EUC-KR(CP949) decoding
    let utf8_string = match String::from_utf8(raw_bytes.clone()) {
        Ok(s) => s,
        Err(_) => {
            let (cow, _, _) = EUC_KR.decode(&raw_bytes);
            cow.into_owned()
        }
    };

    let mut parse_opts = CsvParseOptions::default()
        .with_null_values(Some(NullValues::AllColumnsSingle("-".into())));
    if let Some(sep) = separator {
        parse_opts = parse_opts.with_separator(sep);
    }

    let cursor = Cursor::new(utf8_string.into_bytes());
    let df = CsvReadOptions::default()
        .with_infer_schema_length(Some(200))
        .with_has_header(has_header)
        .with_parse_options(parse_opts)
        .into_reader_with_file_handle(cursor)
        .finish()?;

    Ok(df)
}
"#
    .to_string()
}

// ─────────────────────────────────────────────────────────────────────────────
// ── emitter unit tests ───────────────────────────────────────────────────────
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Lexer;
    use crate::parser::Parser;

    /// Returns the Program parsed from a source string.
    fn parse(src: &str) -> Program {
        let tokens = Lexer::new(src).tokenize().unwrap();
        Parser::new(tokens).parse().unwrap()
    }

    /// Returns the Rust source generated for a source string.
    fn emit(src: &str) -> String {
        let program = parse(src);
        generate_rust_src(&program, "test.xzz").unwrap()
    }

    #[test]
    fn source_has_train_detects_both_train_forms() {
        for train in [
            "v trained = data |> train(M, target: \"y\");",
            "run data |> train(M, target: \"y\");",
        ] {
            let source = format!(
                "type S = {{ x: float, y: float }}; model M {{ Dense(1) }} v data = load(\"x.csv\") :: S; {train}"
            );
            assert!(source_has_train(&source), "train not detected: {source}");
            assert!(program_has_train(&parse(&source)));
        }
    }

    #[test]
    fn source_has_train_ignores_model_decl_and_plain_pipelines() {
        // A `model` declaration alone does not train.
        assert!(!source_has_train(
            "type S = { x: float }; model M { Dense(1) } v data = load(\"x.csv\") :: S;"
        ));
        // A plain non-DL pipeline does not train.
        assert!(!source_has_train(
            "type S = { x: float }; v data = load(\"x.csv\") :: S;"
        ));
    }

    #[test]
    fn source_has_train_returns_false_on_parse_error() {
        assert!(!source_has_train("run data |> train("));
    }

    #[test]
    fn classification_emission_is_rejected_in_both_train_forms() {
        for train in [
            "v trained = data |> train(M, target: \"y\", metric: \"f1\");",
            "run data |> train(M, target: \"y\");",
        ] {
            let source = format!(
                "type S = {{ x: float, y: float }}; model M {{ Dense(2) }} v data = load(\"x.csv\") :: S; {train}"
            );
            let error = generate_rust_src(&parse(&source), "test.xzz").unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("does not support classification")
            );
        }
    }

    #[test]
    fn unsupported_validation_is_not_silently_emitted_as_sequential() {
        for option in [
            "split: \"random\"",
            "split: \"stratified\"",
            "time_column: \"x\"",
        ] {
            for prefix in ["v trained =", "run"] {
                let source = format!(
                    "type S = {{ x: float, y: float }}; model M {{ Dense(1) }} v data = load(\"x.csv\") :: S; {prefix} data |> train(M, target: \"y\", validation_split: 0.2, {option});"
                );
                let error = generate_rust_src(&parse(&source), "test.xzz").unwrap_err();
                assert!(error.to_string().contains("sequential holdout only"));
            }
        }
    }

    #[test]
    fn emit_rust_has_polars_imports() {
        let out = emit(
            "type S = { date: string, pm10: float };
             v a = load(\"x.csv\") :: S |> select([date, pm10]);",
        );
        assert!(
            out.contains("use polars::prelude::*;"),
            "polars import 없음"
        );
        assert!(
            out.contains("use encoding_rs::EUC_KR;"),
            "EUC_KR import 없음"
        );
    }

    #[test]
    fn emit_rust_contains_csv_loader() {
        let out = emit(
            "type S = { a: string };
             v p = load(\"x.csv\") :: S;",
        );
        assert!(out.contains("fn load_csv("), "load_csv 헬퍼 없음");
        assert!(out.contains("CsvReadOptions"), "CsvReadOptions 없음");
    }

    #[test]
    fn emit_rust_maps_load_and_collect() {
        let out = emit(
            "type S = { a: string, b: float };
             v p = load(\"x.csv\") :: S |> filter(b > 10) |> mean(\"b\");",
        );
        assert!(out.contains("load_csv("), "load_csv 없음");
        assert!(out.contains(".collect()"), ".collect() 없음");
        assert!(out.contains("mean"), "mean 집계 없음");
    }

    #[test]
    fn emit_rust_emits_burn_for_dl_program() {
        let out = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> ReLU() -> Dense(1) }
             v data = load(\"x.csv\") :: S |> train(M, target: \"y\", epochs: 3);",
        );
        assert!(out.contains("use burn::"), "burn import 없음");
        assert!(out.contains("struct M<B: Backend>"), "모델 구조체 없음");
        assert!(out.contains("Adam"), "Adam 옵티마이저 없음");
    }

    /// Emit stage: a chain ending in Conv1d/Embedding (no final `Dense(1)`)
    /// produces a multi-output `forward`; the emit path must flag it.
    #[test]
    fn emit_output_dim_warning_flags_non_scalar_final_layer() {
        let conv_only = vec![
            LayerKind::Conv1d {
                out_channels: 4,
                kernel_size: 3,
            },
            LayerKind::ReLU,
        ];
        let msg = emit_output_dim_warning("CNN", &conv_only, None).expect("경고 없음");
        assert!(msg.contains("CNN"), "모델명 누락: {msg}");
        assert!(msg.contains("Dense(1)"), "안내 누락: {msg}");

        let embedding_only = vec![
            LayerKind::Embedding {
                vocab: EmbeddingVocab::Shared(5),
                embed_dim: 2,
            },
            LayerKind::ReLU,
        ];
        assert!(
            emit_output_dim_warning("E", &embedding_only, None).is_some(),
            "Embedding 종단 경고 없음"
        );

        let dense_n = vec![LayerKind::Dense(4), LayerKind::ReLU, LayerKind::Dense(2)];
        assert!(
            emit_output_dim_warning("D", &dense_n, None).is_some(),
            "Dense(n!=1) 종단 경고 없음"
        );
    }

    /// A chain ending in `Dense(1)` (the scalar regression shape) must not warn.
    #[test]
    fn emit_output_dim_warning_accepts_final_dense_one() {
        let ok = vec![
            LayerKind::Conv1d {
                out_channels: 4,
                kernel_size: 3,
            },
            LayerKind::ReLU,
            LayerKind::Dense(1),
        ];
        assert!(
            emit_output_dim_warning("M", &ok, None).is_none(),
            "오경고 발생"
        );
    }

    /// With a known feature count the emit warning agrees with the checker: a
    /// `Conv1d(1, ..)` on a single feature is scalar, so it must not over-warn.
    #[test]
    fn emit_output_dim_warning_uses_input_dim_when_known() {
        let conv_one = vec![
            LayerKind::Conv1d {
                out_channels: 1,
                kernel_size: 3,
            },
            LayerKind::ReLU,
        ];
        // Structurally non-`Dense(1)` (would warn without a schema) …
        assert!(emit_output_dim_warning("C1", &conv_one, None).is_some());
        // … but a single-feature `Conv1d(1, ..)` is scalar, so no warning.
        assert!(
            emit_output_dim_warning("C1", &conv_one, Some(1)).is_none(),
            "input_dim=1 Conv1d(1) 오경고"
        );
        // Two features make it genuinely multi-output.
        assert!(emit_output_dim_warning("C1", &conv_one, Some(2)).is_some());

        // A classification head `Dense(k > 1)` is decoded at runtime, not warned.
        let classifier = vec![LayerKind::Dense(4), LayerKind::Dense(3)];
        assert!(
            emit_output_dim_warning("K", &classifier, Some(2)).is_none(),
            "분류 헤드 오경고"
        );
    }

    /// VarDecl form `v m = ... |> train(...)` must emit the real Burn training
    /// block (not the old placeholder comment).
    #[test]
    fn emit_rust_vardecl_train_emits_training_block() {
        let out = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: S |> train(M, target: \"y\", epochs: 3);",
        );
        assert!(
            out.contains("extract_xy(&data, \"y\")"),
            "VarDecl train 학습 블록 누락: {out}"
        );
        assert!(
            out.contains("AdamConfig::new().init::<TrainBackend, _>()"),
            "VarDecl train 옵티마이저 누락: {out}"
        );
        assert!(
            out.contains("checkpoints/M"),
            "VarDecl train 체크포인트 저장 누락: {out}"
        );
        assert!(
            !out.contains("Burn training runs at xazz execution"),
            "구 placeholder 주석이 남음: {out}"
        );
    }

    /// Non-sweep DL programs must not emit the sweep-only helpers
    /// (`XzSweepRow`/`xz_sweep_compare`/`xz_regression_metrics`), otherwise the
    /// generated code carries unused items / `dead_code` warnings.
    #[test]
    fn emit_rust_nonsweep_omits_sweep_helpers() {
        let out = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: S |> train(M, target: \"y\", epochs: 3);",
        );
        assert!(
            !out.contains("struct XzSweepRow"),
            "비스윕 코드에 XzSweepRow가 emit됨: {out}"
        );
        assert!(
            !out.contains("fn xz_sweep_compare("),
            "비스윕 코드에 xz_sweep_compare가 emit됨: {out}"
        );
        assert!(
            !out.contains("fn xz_regression_metrics("),
            "비스윕 코드에 xz_regression_metrics가 emit됨: {out}"
        );
        assert!(
            out.contains("fn extract_xy("),
            "비스윕 필수 헬퍼(extract_xy) 누락: {out}"
        );
    }

    /// VarDecl form with list-valued args still emits the grid-search block.
    #[test]
    fn emit_rust_vardecl_sweep_emits_combo_loop() {
        let out = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: S
                 |> train(M, target: \"y\", epochs: [3, 5], lr: [0.01, 0.001]);",
        );
        assert!(
            out.contains("let combos: Vec<(usize, f64, Option<usize>)> = vec![(3,"),
            "VarDecl 스윕 조합 목록 누락: {out}"
        );
        assert!(
            out.contains("best combo"),
            "VarDecl 스윕 최적 조합 출력 누락: {out}"
        );
    }

    /// D3 Embedding: a shared vocab is replicated per input column into one
    /// combined table, and each column's index is offset into its row range.
    #[test]
    fn emit_rust_embedding_shared_vocab() {
        let out = emit(
            "type S = { a: float, b: float, y: float };
             model M { Embedding(10, 4) -> ReLU() -> Dense(1) }
             v data = load(\"x.csv\") :: S;
             run data |> train(M, target: \"y\", epochs: 3);",
        );
        assert!(
            out.contains("embed_vocab0: Vec<usize> = vec![10; input_dim];"),
            "shared vocab 복제 누락: {out}"
        );
        assert!(
            out.contains("EmbeddingConfig::new(embed_vocab0.iter().sum::<usize>(), 4)"),
            "결합 임베딩 테이블 누락: {out}"
        );
        assert!(
            out.contains("Tensor::cat(cols, 1).int()"),
            "컬럼별 인덱스 결합 누락: {out}"
        );
        assert!(
            out.contains("keep raw category indices"),
            "정규화 생략 누락: {out}"
        );
    }

    /// D3 Embedding: a per-column list is emitted verbatim with a length assert.
    #[test]
    fn emit_rust_embedding_per_column_vocab() {
        let out = emit(
            "type S = { a: float, b: float, y: float };
             model M { Embedding([3, 5], 2) -> ReLU() -> Dense(1) }
             v data = load(\"x.csv\") :: S;
             run data |> train(M, target: \"y\", epochs: 3);",
        );
        assert!(
            out.contains("embed_vocab0: Vec<usize> = vec![3, 5];"),
            "per-column vocab 누락: {out}"
        );
        assert!(
            out.contains("assert_eq!(embed_vocab0.len(), input_dim"),
            "길이 검증 누락: {out}"
        );
    }

    /// Issue #278: a per-column vocab whose length does not match the training
    /// feature count fails at emit time instead of panicking in the generated
    /// program. Both `train()` forms are checked.
    #[test]
    fn emit_rust_rejects_embedding_vocab_length_mismatch() {
        for prefix in ["v trained =", "run"] {
            let source = format!(
                "type S = {{ a: float, b: float, y: float }};
                 model M {{ Embedding([3, 5, 7], 2) -> Dense(1) }}
                 v data = load(\"x.csv\") :: S;
                 {prefix} data |> train(M, target: \"y\", epochs: 3);"
            );
            let error = generate_rust_src(&parse(&source), "test.xzz").unwrap_err();
            assert!(error.to_string().contains("per-column vocab"), "{error}");
        }
    }

    /// A matching per-column vocab still emits, with the `assert_eq!` kept as the
    /// last-resort runtime guard.
    #[test]
    fn emit_rust_accepts_matching_embedding_vocab_length() {
        let out = emit(
            "type S = { a: float, b: float, y: float };
             model M { Embedding([3, 5], 2) -> Dense(1) }
             v data = load(\"x.csv\") :: S;
             run data |> train(M, target: \"y\", epochs: 3);",
        );
        assert!(out.contains("vec![3, 5]"), "{out}");
    }

    /// D3 sweep: list-valued train args emit a cartesian grid loop + best tracking.
    #[test]
    fn emit_rust_sweep_emits_combo_loop() {
        let out = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: S;
             run data |> train(M, target: \"y\", epochs: [3, 5], lr: [0.01, 0.001]);",
        );
        assert!(
            out.contains("let combos: Vec<(usize, f64, Option<usize>)> = vec![(3,"),
            "스윕 조합 목록 누락: {out}"
        );
        assert!(out.contains("(5,"), "두 번째 에폭 조합 누락: {out}");
        assert!(out.contains("best combo"), "최적 조합 출력 누락: {out}");
    }

    /// The emitted default batch size must match `xazz-exec`: `batch:` omitted
    /// resolves to `train_n.min(256)` at runtime (both single-run and sweep),
    /// while an explicit `batch:` is honored verbatim.
    #[test]
    fn emit_rust_batch_default_parity() {
        let single_default = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: S |> train(M, target: \"y\", epochs: 3);",
        );
        assert!(
            single_default.contains("let batch_size: usize = (train_n.min(256)).max(1);"),
            "단일 실행 기본 배치가 런타임과 불일치: {single_default}"
        );

        let single_explicit = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: S |> train(M, target: \"y\", epochs: 3, batch_size: 8);",
        );
        assert!(
            single_explicit.contains("let batch_size: usize = (8).max(1);"),
            "명시 배치가 반영되지 않음: {single_explicit}"
        );

        let sweep_default = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: S
                 |> train(M, target: \"y\", epochs: [3, 5], lr: [0.01, 0.001]);",
        );
        assert!(
            sweep_default.contains("None)"),
            "스윕 기본 배치가 None 으로 방출되지 않음: {sweep_default}"
        );
        assert!(
            sweep_default
                .contains("let batch_size = batch_opt.unwrap_or(train_n.min(256)).max(1);"),
            "스윕 기본 배치 해석이 런타임과 불일치: {sweep_default}"
        );
    }

    /// D3 sweep: the emitted selection reflects `metric:` instead of hard-coded
    /// train MSE — the metric helper is emitted and each combo is scored by the
    /// requested metric (R² negated so minimising the score maximises R²).
    #[test]
    fn emit_rust_sweep_metric_selects_by_metric() {
        let out = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: S;
             run data |> train(M, target: \"y\", epochs: [3, 5], metric: \"r2\");",
        );
        assert!(
            out.contains("let metric = \"r2\";"),
            "metric 선택값이 emit되지 않음: {out}"
        );
        assert!(
            out.contains("fn xz_regression_metrics("),
            "회귀 지표 헬퍼 누락: {out}"
        );
        assert!(
            out.contains("\"r2\" => -if val_n > 0 { val_r2 } else { train_r2 },"),
            "R² 점수 부호 처리 누락: {out}"
        );
        assert!(
            out.contains("if rows[i].score < rows[best_pos].score"),
            "metric 기반 최적 조합 비교 누락: {out}"
        );
    }

    /// D3 sweep: `sort:`/`tiebreak:`/`top:` are reflected in the emitted report —
    /// the comparator helper is emitted, the requested sort/tiebreak axes reach
    /// the generated code, and the `top` filter is emitted.
    #[test]
    fn emit_rust_sweep_sort_tiebreak_top_reflected() {
        let out = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: S;
             run data |> train(M, target: \"y\", epochs: [3, 5], lr: [0.01, 0.001], sort: \"lr\", tiebreak: [batch, epochs], top: 2);",
        );
        assert!(
            out.contains("fn xz_sweep_compare("),
            "스윕 정렬 비교 헬퍼 누락: {out}"
        );
        assert!(
            out.contains("let sort = \"lr\";"),
            "sort 축이 emit되지 않음: {out}"
        );
        assert!(
            out.contains("let tiebreak: Vec<&str> = vec![\"batch\", \"epochs\"];"),
            "tiebreak 축이 순서대로 emit되지 않음: {out}"
        );
        assert!(
            out.contains("let top: Option<usize> = Some(2);"),
            "top 필터가 emit되지 않음: {out}"
        );
        assert!(
            out.contains("rows.sort_by(|a, b| xz_sweep_compare(a, b, sort, &tiebreak));"),
            "정렬 적용 코드 누락: {out}"
        );
    }

    /// D3 sweep: no `sort:`/`tiebreak:`/`top:` still emits the default metric
    /// sort, an empty tiebreak, and no top filter.
    #[test]
    fn emit_rust_sweep_default_sort_emitted() {
        let out = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: S;
             run data |> train(M, target: \"y\", epochs: [3, 5], lr: [0.01, 0.001]);",
        );
        assert!(
            out.contains("let sort = \"metric\";"),
            "기본 sort 값 누락: {out}"
        );
        assert!(
            out.contains("let tiebreak: Vec<&str> = vec![];"),
            "빈 tiebreak emit 누락: {out}"
        );
        assert!(
            out.contains("let top: Option<usize> = None;"),
            "top 비활성 emit 누락: {out}"
        );
    }

    /// D3 sweep: `validation_split:` + `patience:` emit validation-loss tracking
    /// and early stopping inside the combo loop.
    #[test]
    fn emit_rust_sweep_early_stopping_patience() {
        let out = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: S;
             run data |> train(M, target: \"y\", epochs: [3, 5], validation_split: 0.2, patience: 3);",
        );
        assert!(
            out.contains("let val_n = (n as f64 * 0.2) as usize;"),
            "검증 분할 emit 누락: {out}"
        );
        assert!(
            out.contains("let patience: Option<usize> = Some(3);"),
            "patience emit 누락: {out}"
        );
        assert!(
            out.contains("if val_n > 0 && epochs_no_improve >= p"),
            "조기 종료 조건 누락: {out}"
        );
        assert!(
            out.contains("final_val_loss = vloss.into_data().to_vec::<f32>()"),
            "검증 손실 계산 누락: {out}"
        );
    }

    /// D3 sweep: each epoch prints val_loss when a validation split is set, so
    /// convergence and early stopping are visible in generated code (issue #129).
    #[test]
    fn emit_rust_sweep_epoch_prints_val_loss() {
        let out = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: S;
             run data |> train(M, target: \"y\", epochs: [3, 5], validation_split: 0.2);",
        );
        assert!(
            out.contains("val_loss = {v:.6}"),
            "에폭별 val_loss 출력 누락: {out}"
        );
        assert!(
            out.contains("train_loss = {:.6}{}"),
            "에폭 출력이 train_loss/val_loss 형식이 아님: {out}"
        );
    }

    /// D3 sweep: the emitted report table carries split-preferred MAE/R² columns
    /// alongside val/train loss and the selected metric, mirroring the runtime
    /// `print_sweep_report` table.
    #[test]
    fn emit_rust_sweep_table_shows_mae_and_r2_columns() {
        let out = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: S;
             run data |> train(M, target: \"y\", epochs: [3, 5], validation_split: 0.2);",
        );
        assert!(
            out.contains("\"MAE\", \"R²\", \"metric\""),
            "MAE/R² 표 헤더 누락: {out}"
        );
        assert!(
            out.contains("mae: f64,") && out.contains("r2: f64,"),
            "XzSweepRow에 mae/r2 필드 누락: {out}"
        );
        assert!(
            out.contains("let mae = if val_n > 0 { val_mae } else { train_mae };")
                && out.contains("let r2 = if val_n > 0 { val_r2 } else { train_r2 };"),
            "분할 우선 MAE/R² 계산 누락: {out}"
        );
        assert!(
            out.contains("r.mae.is_finite()") && out.contains("r.r2.is_finite()"),
            "MAE/R² 비유한 폴백 누락: {out}"
        );
    }

    /// No `patience:` leaves early stopping disabled in the emitted sweep.
    #[test]
    fn emit_rust_sweep_without_patience_disables_early_stop() {
        let out = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: S;
             run data |> train(M, target: \"y\", epochs: [3, 5]);",
        );
        assert!(
            out.contains("let patience: Option<usize> = None;"),
            "patience 비활성 emit 누락: {out}"
        );
    }

    /// Single (non-sweep) train: `validation_split:` + `patience:` emit the same
    /// per-epoch val_loss tracking and early stopping as the sweep path and
    /// `xazz-exec` (D3 parity). The contiguous-range slicer must be emitted too.
    #[test]
    fn emit_rust_single_train_early_stopping_patience() {
        let out = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: S
                 |> train(M, target: \"y\", epochs: 3, validation_split: 0.2, patience: 3);",
        );
        assert!(
            out.contains("let val_n = (n as f64 * 0.2) as usize;"),
            "단일 학습 검증 분할 emit 누락: {out}"
        );
        assert!(
            out.contains("let patience: Option<usize> = Some(3);"),
            "단일 학습 patience emit 누락: {out}"
        );
        assert!(
            out.contains("if val_n > 0 && epochs_no_improve >= p"),
            "단일 학습 조기 종료 조건 누락: {out}"
        );
        assert!(
            out.contains("final_val_loss = vloss.into_data().to_vec::<f32>()"),
            "단일 학습 검증 손실 계산 누락: {out}"
        );
        assert!(
            out.contains("val_loss = {v:.6}"),
            "단일 학습 에폭별 val_loss 출력 누락: {out}"
        );
        assert!(
            out.contains("fn make_both_tensors("),
            "검증 배치 헬퍼 누락: {out}"
        );
        assert!(
            !out.contains("struct XzSweepRow"),
            "단일 학습에 스윕 헬퍼가 emit됨: {out}"
        );
    }

    /// A single train without a validation split must not carry the
    /// validation-only block or the `make_both_tensors` helper (no unused items).
    #[test]
    fn emit_rust_single_train_without_validation_omits_val_block() {
        let out = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: S |> train(M, target: \"y\", epochs: 3);",
        );
        assert!(
            out.contains("let train_n = n;"),
            "검증 없는 단일 학습 train_n emit 누락: {out}"
        );
        assert!(
            !out.contains("fn make_both_tensors("),
            "검증 없는 단일 학습에 make_both_tensors가 emit됨: {out}"
        );
        assert!(
            !out.contains("best_val_loss"),
            "검증 없는 단일 학습에 val_loss 추적이 emit됨: {out}"
        );
    }

    #[test]
    fn emit_rust_skips_burn_for_plain_program() {
        let out = emit(
            "type S = { a: string };
             v p = load(\"x.csv\") :: S |> select([a]);",
        );
        assert!(
            !out.contains("use burn::"),
            "DL 없는 프로그램에 burn import 생성됨"
        );
    }

    #[test]
    fn emit_rust_contains_source_comment() {
        let out = emit("type S = { a: string }; v p = load(\"x.csv\") :: S;");
        assert!(out.contains("test.xzz"), "소스 경로 주석 없음");
        assert!(out.contains("Auto-generated by xazzLang"), "헤더 없음");
    }

    /// Verifies round-trip that string values with quotes/backslashes in select/fillNull
    /// are safely escaped when inserted into generated code.
    #[test]
    fn emit_rust_escapes_quotes_and_backslashes_in_strings() {
        let out = emit(
            "type S = { a: string };
             v p = load(\"x.csv\") :: S
               |> fillNull(\"a\", \"a\\\"b\")
               |> fillNull(\"a\", \"x\\\\y\");",
        );
        assert!(
            out.contains(".fill_null(lit(\"a\\\"b\"))"),
            "fillNull 따옴표 이스케이프 누락: {}",
            out
        );
        assert!(
            out.contains(".fill_null(lit(\"x\\\\y\"))"),
            "fillNull 백슬래시 이스케이프 누락: {}",
            out
        );
    }

    /// Column names with quotes in select are safely escaped.
    #[test]
    fn emit_rust_escapes_quotes_in_select_columns() {
        let out = emit(
            "type S = { a: string };
             v p = load(\"x.csv\") :: S |> select([a]);",
        );
        assert!(
            out.contains(".select([col(\"a\")])"),
            "select 컬럼 생성 누락: {}",
            out
        );
    }

    /// v0.23 agg([...]) with a preceding groupBy → group_by(...).agg([aliased...]).
    #[test]
    fn emit_rust_group_by_agg_list() {
        let out = emit(
            "type S = { g: string, val: float };
             v p = load(\"x.csv\") :: S
               |> groupBy(\"g\")
               |> agg([min(\"val\"), mean(\"val\"), max(\"val\")]);",
        );
        assert!(
            out.contains(".group_by([col(\"g\")])"),
            "group_by 누락: {out}"
        );
        assert!(out.contains(".agg(["), ".agg([ 누락: {out}");
        assert!(out.contains(".alias(\"val_min\")"), "alias 누락: {out}");
        assert!(out.contains(".alias(\"val_mean\")"), "alias 누락: {out}");
        assert!(out.contains(".alias(\"val_max\")"), "alias 누락: {out}");
    }

    /// v0.23 agg([...]) without a group → select([...]) aggregate.
    #[test]
    fn emit_rust_ungrouped_agg_list() {
        let out = emit(
            "type S = { g: string, val: float };
             v p = load(\"x.csv\") :: S |> agg([mean(\"val\")]);",
        );
        assert!(
            out.contains(".select([col(\"val\").mean().alias(\"val_mean\")])"),
            "ungrouped agg 누락: {out}"
        );
    }

    /// #165 scale emits a real `(x - center) / spread` with_columns block that
    /// mirrors the runtime (including the degenerate-spread fallback), instead of
    /// the old runtime-only comment.
    #[test]
    fn emit_rust_scale_applies_center_spread() {
        let out = emit(
            "type S = { a: float };
             v p = load(\"x.csv\") :: S |> scale(\"a\", method: \"zscore\");",
        );
        assert!(
            !out.contains("column rescaled in place"),
            "scale 이 아직 주석으로만 방출됨: {out}"
        );
        assert!(
            out.contains("col(\"a\").cast(DataType::Float64).mean().alias(\"c\")"),
            "zscore center 식 누락: {out}"
        );
        assert!(
            out.contains("col(\"a\").cast(DataType::Float64).std(1).alias(\"s\")"),
            "zscore spread 식 누락: {out}"
        );
        assert!(
            out.contains(".filter(|v| v.is_finite() && *v != 0.0).unwrap_or(1.0)"),
            "degenerate spread 폴백 누락: {out}"
        );
        assert!(
            out.contains(
                "((col(\"a\").cast(DataType::Float64) - lit(__xz_center)) / lit(__xz_spread)).alias(\"a\")"
            ),
            "scale 적용 식 누락: {out}"
        );
    }

    /// scale `as:` adds a new column and keeps the original; minmax/robust emit
    /// their own center/spread expressions.
    #[test]
    fn emit_rust_scale_as_and_methods() {
        let out = emit(
            "type S = { a: float, b: float };
             v p = load(\"x.csv\") :: S
               |> scale(\"a\", method: \"minmax\", as: \"a_scaled\")
               |> scale(\"b\", method: \"robust\");",
        );
        assert!(
            out.contains(".alias(\"a_scaled\")"),
            "scale as: 새 컬럼 별칭 누락: {out}"
        );
        assert!(
            out.contains("col(\"a\").cast(DataType::Float64).min().alias(\"c\")"),
            "minmax center 식 누락: {out}"
        );
        assert!(
            out.contains(
                "(col(\"a\").cast(DataType::Float64).max() - col(\"a\").cast(DataType::Float64).min()).alias(\"s\")"
            ),
            "minmax spread 식 누락: {out}"
        );
        assert!(
            out.contains("col(\"b\").cast(DataType::Float64).median().alias(\"c\")"),
            "robust center 식 누락: {out}"
        );
        assert!(
            out.contains("QuantileMethod::Linear"),
            "robust IQR 식 누락: {out}"
        );
        assert!(
            out.contains(".alias(\"b\")"),
            "robust in-place 별칭 누락: {out}"
        );
    }

    /// load(sep, header) options are emitted as reader builder calls.
    #[test]
    fn emit_rust_load_separator_and_header_options() {
        let out = emit(
            "type S = { g: string, val: float };
             v p = load(\"x.csv\", sep: \";\", header: false) :: S;",
        );
        assert!(
            out.contains("load_csv(\"x.csv\", false, Some(b'\\x3b'))"),
            "load_csv 옵션 인자 누락: {out}"
        );
        assert!(
            out.contains("separator: Option<u8>"),
            "load_csv 시그니처 누락: {out}"
        );
        assert!(
            out.contains(".with_separator(sep)"),
            "with_separator 누락: {out}"
        );
        assert!(
            out.contains(".with_has_header(has_header)"),
            "with_has_header 누락: {out}"
        );
    }

    /// Training emit must persist the feature order + z-score statistics that
    /// `predict()` replays, and `extract_xy` must return the feature names.
    #[test]
    fn emit_rust_train_writes_normalization_stats_sidecar() {
        let out = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: S |> train(M, target: \"y\", epochs: 3);",
        );
        assert!(
            out.contains("Result<(Vec<f32>, Vec<f32>, usize, Vec<String>)"),
            "extract_xy 가 특성 이름을 반환하지 않음: {out}"
        );
        assert!(
            out.contains("checkpoints/M.stats.json"),
            "정규화 통계 사이드카 기록 누락: {out}"
        );
        assert!(
            out.contains("\"feature_names\": feature_names"),
            "특성 이름 직렬화 누락: {out}"
        );
    }

    /// Generated training must shuffle the batch order per epoch with the same
    /// deterministic LCG as `xazz-exec`, so emitted code reproduces the runtime
    /// training order for both single and sweep runs.
    #[test]
    fn emit_rust_train_epoch_shuffle_parity() {
        let nonsweep = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: S |> train(M, target: \"y\", epochs: 3);",
        );
        assert!(
            nonsweep.contains("fn make_indexed_tensors("),
            "indexed batch helper 누락: {nonsweep}"
        );
        assert!(
            nonsweep.contains(".wrapping_mul(6364136223846793005)"),
            "epoch shuffle LCG 누락: {nonsweep}"
        );
        assert!(
            nonsweep.contains("for chunk in order.chunks("),
            "셔플 순서 기반 배치 누락: {nonsweep}"
        );

        let sweep = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v data = load(\"x.csv\") :: S
                 |> train(M, target: \"y\", epochs: [3, 5], lr: [0.01, 0.001]);",
        );
        assert!(
            sweep.contains("let mut order: Vec<usize> = (0..train_n).collect();"),
            "스윕 epoch shuffle 누락: {sweep}"
        );
        assert!(
            sweep.contains("make_indexed_tensors(&xs, &ys, feature_count, chunk, &device)"),
            "스윕 indexed batch 누락: {sweep}"
        );
    }

    /// `data |> predict(model_var)` must emit a real inference block that loads
    /// the checkpoint + stats sidecar and appends the prediction column instead of
    /// the old placeholder comment.
    #[test]
    fn emit_rust_predict_emits_inference_block() {
        let out = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v ds = load(\"x.csv\") :: S;
             v m = ds |> train(M, target: \"y\", epochs: 3);
             v p = ds |> predict(m, as: \"y_pred\");",
        );
        assert!(
            out.contains("load_file(\"checkpoints/M.json\""),
            "체크포인트 로드 누락: {out}"
        );
        assert!(
            out.contains("model.forward(x).into_data()"),
            "추론 forward 누락: {out}"
        );
        assert!(
            out.contains("with_column(Column::new("),
            "예측 컬럼 부착 누락: {out}"
        );
        assert!(
            out.contains("\"y_pred\".into()"),
            "지정 예측 컬럼명 누락: {out}"
        );
        assert!(
            !out.contains("prediction column added (at xazz execution)"),
            "구 placeholder 주석이 남음: {out}"
        );
    }

    /// The generated header must document the checkpoint + normalization sidecar
    /// that `train()` writes and `predict()` reads, so a standalone build knows
    /// the runtime files it needs (the README limitation mirrors this).
    #[test]
    fn emit_rust_header_documents_predict_runtime_files() {
        let out = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v ds = load(\"x.csv\") :: S;
             v m = ds |> train(M, target: \"y\", epochs: 3);
             v p = ds |> predict(m, as: \"y_pred\");",
        );
        assert!(
            out.contains("[runtime files]"),
            "런타임 파일 안내 누락: {out}"
        );
        assert!(
            out.contains("checkpoints/<Model>.json"),
            "체크포인트 안내 누락: {out}"
        );
        assert!(
            out.contains("checkpoints/<Model>.stats.json"),
            "stats 사이드카 안내 누락: {out}"
        );
        assert!(
            out.contains("predict() needs both files present"),
            "predict 파일 요건 안내 누락: {out}"
        );
    }

    /// The console "how to run" hint must match the generated header: a DL program
    /// needs the Burn/serde_json deps and the `checkpoints/` runtime files, while a
    /// plain Polars program must not mention them.
    #[test]
    fn usage_hint_lists_dl_runtime_deps_and_files() {
        let program = parse(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v ds = load(\"x.csv\") :: S;
             v m = ds |> train(M, target: \"y\", epochs: 3);
             v p = ds |> predict(m, as: \"y_pred\");",
        );
        let hint = usage_hint(&program, "out.rs");
        assert!(hint.contains("polars"), "polars 안내 누락: {hint}");
        assert!(
            hint.contains("encoding_rs"),
            "encoding_rs 안내 누락: {hint}"
        );
        assert!(
            hint.contains("burn        = { version = \"0.21\""),
            "burn 의존성 안내 누락: {hint}"
        );
        assert!(
            hint.contains("burn-ndarray = { version = \"0.21\""),
            "burn-ndarray 의존성 안내 누락: {hint}"
        );
        assert!(
            hint.contains("serde_json   = \"1.0\""),
            "serde_json 의존성 안내 누락: {hint}"
        );
        assert!(
            hint.contains("checkpoints/<Model>.json"),
            "체크포인트 런타임 파일 안내 누락: {hint}"
        );
        assert!(
            hint.contains("checkpoints/<Model>.stats.json"),
            "stats 사이드카 안내 누락: {hint}"
        );
        assert!(
            hint.contains("predict() 는 두 파일이 모두 필요합니다"),
            "predict 파일 요건 안내 누락: {hint}"
        );
    }

    #[test]
    fn usage_hint_omits_dl_deps_for_plain_program() {
        let program = parse(
            "type S = { a: string, b: float };
             v p = load(\"x.csv\") :: S |> select([a, b]);",
        );
        let hint = usage_hint(&program, "out.rs");
        assert!(hint.contains("polars"), "polars 안내 누락: {hint}");
        assert!(
            !hint.contains("burn"),
            "비-DL 프로그램에 burn 안내가 남음: {hint}"
        );
        assert!(
            !hint.contains("checkpoints/"),
            "비-DL 프로그램에 런타임 파일 안내가 남음: {hint}"
        );
    }

    /// A `predict` with no `as:` uses `<target>_pred` and, when followed by more
    /// operators, restarts a lazy chain on the materialized prediction frame.
    #[test]
    fn emit_rust_predict_default_column_and_relazy_chain() {
        let out = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v ds = load(\"x.csv\") :: S;
             v m = ds |> train(M, target: \"y\", epochs: 3);
             v p = ds |> predict(m) |> rename(\"y\", \"y_actual\") |> take(5);",
        );
        assert!(
            out.contains("\"y_pred\".into()"),
            "기본 예측 컬럼명(y_pred) 누락: {out}"
        );
        assert!(
            out.contains("let p = p.clone().lazy()"),
            "predict 이후 lazy 체인 재시작 누락: {out}"
        );
        assert!(
            out.contains(".rename([\"y\"], [\"y_actual\"], false)"),
            "predict 이후 rename 누락: {out}"
        );
        assert!(out.contains(".limit(5)"), "predict 이후 take 누락: {out}");
    }

    /// A sweep-trained model has no single canonical checkpoint, so `predict`
    /// falls back to a comment rather than referencing a nonexistent checkpoint.
    #[test]
    fn emit_rust_predict_sweep_falls_back_to_comment() {
        let out = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v ds = load(\"x.csv\") :: S;
             v m = ds |> train(M, target: \"y\", epochs: [3, 5]);
             v p = ds |> predict(m, as: \"y_pred\");",
        );
        assert!(
            out.contains("스윕 모델은 예측 대상 체크포인트가 모호해 emit 미지원"),
            "스윕 predict 폴백 주석 누락: {out}"
        );
        assert!(
            !out.contains("load_file(\"checkpoints/M.json\""),
            "스윕 predict 가 체크포인트를 잘못 참조함: {out}"
        );
    }

    /// A model whose final layer is not `Dense(1)` returns more than one value per
    /// row, so the emitted `predict()` block would append `n * out_dim` values to an
    /// `n`-row frame and fail in `with_column`. `emit rust` must fall back to a
    /// comment instead of generating that guaranteed-to-fail block (mirrors the
    /// sweep fallback). A final `Dense(k > 1)` never reaches here — it is rejected
    /// earlier as unsupported classification — so this exercises a Conv1d tail.
    #[test]
    fn emit_rust_predict_non_scalar_output_falls_back_to_comment() {
        let out = emit(
            "type S = { a: float, y: float };
             model M { Conv1d(4, 3) -> ReLU() }
             v ds = load(\"x.csv\") :: S;
             v m = ds |> train(M, target: \"y\", epochs: 3);
             v p = ds |> predict(m, as: \"y_pred\");",
        );
        assert!(
            out.contains("마지막 레이어가 Dense(1) 이 아니어서 emit 미지원"),
            "비-스칼라 predict 폴백 주석 누락: {out}"
        );
        assert!(
            !out.contains("load_file(\"checkpoints/M.json\""),
            "비-스칼라 predict 가 잘못된 추론 블록을 방출함: {out}"
        );
    }

    /// The scalar regression path still emits the real inference block: the
    /// non-scalar fallback must not catch a final `Dense(1)`.
    #[test]
    fn emit_rust_predict_scalar_output_emits_block() {
        let out = emit(
            "type S = { a: float, y: float };
             model M { Dense(4) -> Dense(1) }
             v ds = load(\"x.csv\") :: S;
             v m = ds |> train(M, target: \"y\", epochs: 3);
             v p = ds |> predict(m, as: \"y_pred\");",
        );
        assert!(
            out.contains("load_file(\"checkpoints/M.json\""),
            "Dense(1) predict 추론 블록 누락: {out}"
        );
        assert!(
            !out.contains("마지막 레이어가 Dense(1) 이 아니어서 emit 미지원"),
            "Dense(1) predict 에 폴백 주석이 잘못 남음: {out}"
        );
    }
}
