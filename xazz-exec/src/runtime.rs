/// xazz-exec/src/runtime.rs — runtime execution engine (v0.18)
///
/// Library module that runs the full compile pipeline for a .xzz source file.
///
/// ⚠️  This module exists only in the xazz-exec crate.
///     xazz-compiler has no Polars dependency, so this module is not there.
///     The CLI (xazz) does not link this module directly; it runs it
///     indirectly through the xazz-runner subprocess.
use std::collections::HashMap;
use std::fs;

use crate::chart::{build_chart_spec, df_to_json_array, write_chart_html};
use xazz_compiler::ast::{LayerKind, LoadOptions, SaveFormat};
use xazz_compiler::ir::{ColType, MLOp, PipelineNode, Schema, SideOp, Source, Step as IrStep};
use xazz_compiler::{Lexer, Parser};
use xazz_core::i18n::{is_korean, tr};

/// Maximum number of rows to inspect for CSV schema inference.
const SCHEMA_INFERENCE_ROWS: usize = 200;

// ─────────────────────────────────────────────────────────────────────────────
// ── Top-level public entry point ──────────────────────────────────────────────
// ─────────────────────────────────────────────────────────────────────────────

/// Runs the full compile+runtime pipeline for a given .xzz source file path.
///
/// - `verbose`: if true, prints the Lexer token stream and AST to stdout.
/// - `output_csv`: if Some(path), saves the final DataFrame result to a CSV file.
pub fn run_pipeline(
    source_path: &str,
    verbose: bool,
    output_csv: Option<&str>,
    optimize: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    // ── STEP 1: Read source file ────────────────────────────────────────────
    let source = fs::read_to_string(source_path).map_err(|e| {
        if is_korean() {
            format!("IO 에러: 파일 읽기 실패 '{}' — {}", source_path, e)
        } else {
            format!("IO error: failed to read file '{}' — {}", source_path, e)
        }
    })?;

    eprintln!(
        "[xazz] {}: {}  ({} bytes)",
        tr("input", "입력"),
        source_path,
        source.len()
    );

    // ── STEP 2: Lexer — tokenizing ─────────────────────────────────────────
    let mut lexer = Lexer::new(&source);
    let tokens = lexer
        .tokenize()
        .map_err(|e| format!("[xazz LEXER ERROR] {}", e))?;

    eprintln!(
        "[xazz] Lexer {}: {} {}",
        tr("complete", "완료"),
        tokens.len(),
        tr("tokens", "토큰")
    );

    if verbose {
        println!();
        println!("⚡ STEP 1. Tokenized Stream (Lexer)");
        println!("{}", "─".repeat(60));
        for token in &tokens {
            println!(
                "  [{:>4}:{:<3}] {:?}",
                token.span.line, token.span.col, token.kind
            );
        }
        println!();
    }

    // ── STEP 3: Parser — build AST ─────────────────────────────────────────
    let mut parser = Parser::new(tokens);
    let program = parser
        .parse()
        .map_err(|e| format!("[xazz PARSER ERROR] {}", e))?;

    // ── STEP 3.25: Module resolution — expand `import "path.xzz"` (issue #69) ──
    // Imported type/model/pipeline declarations are inlined into a merged AST;
    // module source texts are retained so the policy gate can scan them too.
    // Module paths resolve relative to the main file's directory.
    let source_dir = std::path::Path::new(source_path)
        .parent()
        .map(|p| {
            if p.as_os_str().is_empty() {
                std::path::PathBuf::from(".")
            } else {
                p.to_path_buf()
            }
        })
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let resolved =
        xazz_compiler::modules::resolve_imports(&program, &source_dir).map_err(|errs| {
            format!(
                "[xazz MODULE ERROR] {}\n{}",
                tr("module resolution failed", "모듈 해석 실패"),
                errs.join("\n")
            )
        })?;
    let program = resolved.program;

    eprintln!(
        "[xazz] Parser {}: {} AST {} ({} {})",
        tr("complete", "완료"),
        program.stmts.len(),
        tr("nodes", "노드"),
        resolved.modules.len(),
        tr("modules", "모듈")
    );

    // ── STEP 3.5: Static semantic analysis (Type Checker) + Typed IR generation — pre-execution defect detection ─
    // analyze_program produces diagnostics and IR in a **single pass**, eliminating double inference.
    let (check, mut ir) = xazz_compiler::analyze_program(&program);
    if !check.errors.is_empty() || !check.warnings.is_empty() {
        eprintln!(
            "[xazz] {}: {} {} / {} {}",
            tr("static analysis", "정적 분석"),
            check.errors.len(),
            tr("errors", "오류"),
            check.warnings.len(),
            tr("warnings", "경고")
        );
        for err in &check.errors {
            eprintln!("  [xazz DIAGNOSTIC ERROR] {}", err.message);
        }
        for warn in &check.warnings {
            eprintln!("  [xazz DIAGNOSTIC WARN]  {}", warn.message);
        }
        // [xazz:diagnostics] JSON marker — parseable by server/IDE
        let diag_json = serde_json::json!({
            "errors": check.errors.iter().map(|e| e.message.clone()).collect::<Vec<_>>(),
            "warnings": check.warnings.iter().map(|e| e.message.clone()).collect::<Vec<_>>(),
        });
        println!(
            "[xazz:diagnostics] {}",
            serde_json::to_string(&diag_json).unwrap_or_default()
        );
    }

    // ── STEP 3.55: Type-checker errors block execution (fail-closed) ───────
    // If semantic errors were passed through as advisory only, Polars would raise
    // more obscure panics on bad data, so execution stops on semantic errors. (Warnings remain non-blocking)
    if !check.errors.is_empty() {
        return Err(format!(
            "[xazz TYPECHECK ERROR] {} {} {} — {}. {}: {}",
            check.errors.len(),
            tr("static analysis errors", "정적 분석 오류"),
            tr("aborting execution", "건"),
            tr("execution stopped", "실행을 중단합니다"),
            tr("first error", "첫 번째 오류"),
            check.errors[0].message
        )
        .into());
    }

    // ── STEP 3.6: Policy-as-Code static guardrail — pre-execution security block (issue #2) ─
    //
    // This gate is the final checkpoint. The CLI (`xazz run`) and API server
    // (`POST /execute`) each run the same check at their front end, but this is
    // the only place that actually runs Polars, so every path must pass through here.
    //
    // If the policy cannot be loaded, execution is **refused** (fail-closed).
    let active = xazz_compiler::load_active_policy().map_err(|e| {
        let report = xazz_compiler::policy_load_failure_report(&e);
        emit_policy_marker(&report);
        format!("[xazz POLICY ERROR] {}", e)
    })?;

    let mut policy_report = xazz_compiler::check_policy_parsed(&program, &source, &active.policy);
    // Imported modules are scanned too (issue #69): their AST is already covered
    // by `check_policy_parsed` on the merged program, but literal/comment scanning
    // needs each module's own source text, so run the text gate per module.
    for (_mod_path, mod_src) in &resolved.modules {
        let module_report = xazz_compiler::check_policy(mod_src, &active.policy);
        if !module_report.safe_to_execute {
            policy_report.safe_to_execute = false;
        }
        policy_report.violations.extend(module_report.violations);
        policy_report.warnings.extend(module_report.warnings);
    }
    emit_policy_marker(&policy_report);

    eprintln!(
        "[xazz] {}: {} ({}) — {}",
        tr("static guardrail", "정적 가드레일"),
        active.policy.id,
        active.origin,
        policy_report.summary()
    );
    for warn in &policy_report.warnings {
        eprintln!("  [xazz POLICY WARN]  {} {}", warn.rule_id, warn.message);
    }

    if !policy_report.safe_to_execute {
        for v in &policy_report.violations {
            eprintln!("  [xazz POLICY BLOCK] {} {}", v.rule_id, v.message);
            eprintln!(
                "                      {}: {}",
                tr("remediation", "보정"),
                v.remediation_hint
            );
        }
        return Err(format!(
            "[xazz POLICY ERROR] {}\n{} `xazz policy <file> --fix` {}.",
            policy_report.summary(),
            tr("execution blocked", "실행이 차단되었습니다"),
            tr(
                "to review a safe alternative",
                "로 안전한 대체 코드를 확인하세요"
            )
        )
        .into());
    }

    if verbose {
        println!();
        println!("⚡ STEP 2. Abstract Syntax Tree (Parser)");
        println!("{}", "─".repeat(60));
        for (i, stmt) in program.stmts.iter().enumerate() {
            println!("  [{}] {:#?}", i, stmt);
        }
        println!();
    }

    // ── STEP 4: Codegen — generate Polars flow mapping string ─────────────────
    //
    // (With Typed IR, string codegen is no longer used in the execution path.
    //  Instead of interpreting the raw AST, we lower the IR. Only the `xazz emit` path keeps it separately.)

    // ── STEP 4.5: IR optimization (optional) — constant folding / Select merging / predicate pushdown ──
    if optimize {
        let before = ir.pipelines.iter().map(|p| p.steps.len()).sum::<usize>();
        ir = xazz_compiler::optimize_program(&ir);
        let after = ir.pipelines.iter().map(|p| p.steps.len()).sum::<usize>();
        eprintln!(
            "[xazz] IR {}: {} → {} ({} {})",
            tr("optimization applied", "최적화 적용"),
            before,
            after,
            before.saturating_sub(after),
            tr("steps reduced", "개 축소")
        );
    }

    // ── STEP 5: Runtime engine (consumes Typed IR) ─────────────────────────

    // Measures only the pipeline execution latency — excludes process boot, lexer, parser, checker.
    // Benchmarks can parse the [xazz:timing] marker to compare "pipeline execution time" alone.
    let timing_start = std::time::Instant::now();

    // 5-A: Build ModelRegistry — collect ModelDecls + log (usable regardless of declaration order)
    let mut model_registry: HashMap<String, Vec<LayerKind>> = HashMap::new();
    for m in &ir.models {
        model_registry.insert(m.name.clone(), m.layers.clone());
        handle_model_decl(&m.name, &m.layers);
    }

    // 5-B: Sequential pipeline execution + SymbolTable management
    let mut symbol_table: HashMap<String, polars::frame::DataFrame> = HashMap::new();
    let mut model_table: HashMap<String, crate::dl::TrainedModel> = HashMap::new();
    // Eager small-source cache: repeated `load()` of the same file + options is
    // read/parsed once and reused (bench: P2/P7 double-scan regression).
    let mut source_cache: HashMap<LoadCacheKey, polars::frame::DataFrame> = HashMap::new();
    // Session privacy budget (ε-budget) — deducted per withDp call, rejects the pipeline when exceeded
    let mut dp_budget = crate::dp::PrivacyBudget::from_env();
    let mut pipeline_count = 0usize;
    let mut last_var_name: Option<String> = None;

    for node in &ir.pipelines {
        pipeline_count += 1;
        let name = node.name.as_deref().unwrap_or("<expr>");

        match execute_node(
            node,
            &symbol_table,
            &model_registry,
            &mut model_table,
            &mut dp_budget,
            &mut source_cache,
        ) {
            Ok(Some(df)) => {
                if let Some(vname) = &node.name {
                    eprintln!(
                        "[xazz] Pipeline #{} '{}' {}: {} × {}",
                        pipeline_count,
                        vname,
                        tr("done", "완료"),
                        df.height(),
                        df.width()
                    );
                    last_var_name = Some(vname.clone());
                    symbol_table.insert(vname.clone(), df);
                } else {
                    eprintln!(
                        "[xazz] Pipeline #{} (ExprStmt) {}: {} × {}",
                        pipeline_count,
                        tr("done", "완료"),
                        df.height(),
                        df.width()
                    );
                }
            }
            Ok(None) if node.yields_model => {
                eprintln!(
                    "[xazz] Pipeline #{} '{}' {}: {}",
                    pipeline_count,
                    name,
                    tr("done", "완료"),
                    tr("trained model created", "학습 모델 생성")
                );
                last_var_name = None;
            }
            Ok(None) => {
                eprintln!(
                    "[xazz] Pipeline #{} (TrainStmt) {}: {}",
                    pipeline_count,
                    tr("done", "완료"),
                    tr(
                        "trained model created (no binding)",
                        "학습 모델 생성 (바인딩 없음)"
                    )
                );
            }
            Err(e) => {
                eprintln!(
                    "[xazz RUNTIME ERROR] Pipeline #{} ('{}') {}: {}",
                    pipeline_count,
                    name,
                    tr("failed", "실패"),
                    e
                );
                return Err(e);
            }
        }
    }

    eprintln!(
        "[xazz] {} — {} {} / {} {} / {} {}",
        tr("done", "완료"),
        program.stmts.len(),
        tr("AST", "AST"),
        ir.types.len(),
        tr("types", "타입"),
        pipeline_count,
        tr("pipelines", "파이프라인")
    );

    // ── [xazz:timing] marker — pipeline execution latency (ms) for benchmarks/monitoring ──
    let pipeline_ms = timing_start.elapsed().as_secs_f64() * 1000.0;

    // 계산 시간은 위에서 확정한다. 필수 출력 저장·직렬화가 실패하면 성공 마커를 내보내지 않는다.
    let final_result = if let Some(ref name) = last_var_name
        && let Some(df) = symbol_table.get(name)
    {
        let api_df = df.head(Some(df.height().min(500)));
        let api_rows = df_to_json_array(&api_df)?;
        let api_schema: Vec<serde_json::Value> = df
            .columns()
            .iter()
            .map(|column| {
                serde_json::json!({
                    "name": column.name().to_string(),
                    "type": column.dtype().to_string(),
                })
            })
            .collect();
        let result_json =
            serde_json::to_string(&serde_json::json!({ "rows": api_rows, "schema": api_schema }))?;
        if let Some(csv_path) = output_csv {
            save_df_as_csv(df, csv_path)?;
        }
        Some((name, df, result_json))
    } else {
        None
    };

    println!(
        "[xazz:timing] {}",
        serde_json::json!({ "pipeline_ms": pipeline_ms })
    );

    // ── STEP 6: Automatic final DataFrame output (Top 5) ───────────────────
    if let Some((name, df, result_json)) = final_result {
        let row_count = df.height().min(5);
        let top5 = df.head(Some(row_count));
        println!();
        println!(
            "📊 [xazz Execution Result: '{}' (Top {} Rows)]",
            name, row_count
        );
        println!("{}", "─".repeat(60));
        println!("{}", top5);

        // ── [xazz:result] JSON marker ──────────────────────────────────────
        println!("[xazz:result] {result_json}");

        // CSV는 성공 마커를 출력하기 전에 저장을 완료했다.
        if let Some(csv_path) = output_csv {
            println!();
            println!("💾 [xazz] CSV {}: {}", tr("saved", "저장 완료"), csv_path);
        }
    }

    Ok(())
}

// ── CSV save helper ─────────────────────────────────────────────────────────
fn save_df_as_csv(
    df: &polars::frame::DataFrame,
    path: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use polars::prelude::{CsvWriter, SerWriter};

    let mut file = std::fs::File::create(path).map_err(|e| {
        if is_korean() {
            format!("CSV 파일 생성 실패 '{}' — {}", path, e)
        } else {
            format!("failed to create CSV file '{}' — {}", path, e)
        }
    })?;

    CsvWriter::new(&mut file)
        .finish(&mut df.clone())
        .map_err(|e| {
            if is_korean() {
                format!("CSV 쓰기 실패 — {}", e)
            } else {
                format!("CSV write failed — {}", e)
            }
        })?;

    Ok(())
}

/// Writes a DataFrame to an artifact file in the requested format (issue #52).
fn save_dataframe(
    df: &polars::frame::DataFrame,
    path: &str,
    format: SaveFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    match format {
        SaveFormat::Csv => save_df_as_csv(df, path),
        SaveFormat::Parquet => save_df_as_parquet(df, path),
        SaveFormat::Arrow => save_df_as_arrow(df, path),
    }
}

fn save_df_as_parquet(
    df: &polars::frame::DataFrame,
    path: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use polars::prelude::ParquetWriter;

    let file = std::fs::File::create(path).map_err(|e| {
        if is_korean() {
            format!("Parquet 파일 생성 실패 '{}' — {}", path, e)
        } else {
            format!("failed to create Parquet file '{}' — {}", path, e)
        }
    })?;
    ParquetWriter::new(file)
        .finish(&mut df.clone())
        .map_err(|e| {
            if is_korean() {
                format!("Parquet 쓰기 실패 — {}", e)
            } else {
                format!("Parquet write failed — {}", e)
            }
        })?;
    Ok(())
}

fn save_df_as_arrow(
    df: &polars::frame::DataFrame,
    path: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use polars::prelude::{IpcWriter, SerWriter};

    let file = std::fs::File::create(path).map_err(|e| {
        if is_korean() {
            format!("Arrow 파일 생성 실패 '{}' — {}", path, e)
        } else {
            format!("failed to create Arrow file '{}' — {}", path, e)
        }
    })?;
    IpcWriter::new(file).finish(&mut df.clone()).map_err(|e| {
        if is_korean() {
            format!("Arrow 쓰기 실패 — {}", e)
        } else {
            format!("Arrow write failed — {}", e)
        }
    })?;
    Ok(())
}

// ── Schema-Based Type Cast ────────────────────────────────────────────────────
fn apply_schema_cast(
    lf: polars::prelude::LazyFrame,
    schema: &Schema,
) -> polars::prelude::LazyFrame {
    use polars::prelude::col;

    let cast_exprs: Vec<polars::prelude::Expr> = schema
        .fields
        .iter()
        .filter_map(|field| {
            let dtype = ir_col_to_dtype(&field.ty);
            dtype.map(|dt| col(field.name.as_str()).cast(dt).alias(field.name.as_str()))
        })
        .collect();

    if cast_exprs.is_empty() {
        lf
    } else {
        lf.with_columns(cast_exprs)
    }
}

/// IR ColType → Polars DataType (for column casting).
fn ir_col_to_dtype(ty: &ColType) -> Option<polars::prelude::DataType> {
    use polars::prelude::DataType;
    match ty.inner() {
        ColType::String => Some(DataType::String),
        ColType::Int => Some(DataType::Int64),
        ColType::Float => Some(DataType::Float64),
        ColType::Bool => Some(DataType::Boolean),
        _ => None,
    }
}

// ── Dynamic Schema Bridge ─────────────────────────────────────────────────────
fn apply_dynamic_bridge(
    lf: polars::prelude::LazyFrame,
    csv_headers: &[String],
    schema: &Schema,
) -> polars::prelude::LazyFrame {
    let map_count = csv_headers.len().min(schema.fields.len());

    let old_names: Vec<&str> = csv_headers[..map_count]
        .iter()
        .map(String::as_str)
        .collect();
    let new_names: Vec<&str> = schema.fields[..map_count]
        .iter()
        .map(|f| f.name.as_str())
        .collect();

    let (rename_old, rename_new): (Vec<&str>, Vec<&str>) = old_names
        .iter()
        .zip(new_names.iter())
        .filter(|(o, n)| o != n)
        .map(|(o, n)| (*o, *n))
        .unzip();

    if rename_old.is_empty() {
        lf
    } else {
        lf.rename(rename_old, rename_new, false)
    }
}

/// Eager counterpart of `apply_dynamic_bridge` + `apply_schema_cast` for an
/// already-materialized small source.
///
/// Renames columns positionally to the declared schema, then casts each column
/// to its declared type — all in place on the in-memory frame. This lets the
/// small-source fast path validate types without a second `LazyFrame::collect()`
/// (which re-materialized and re-transformed the whole frame) and without
/// re-running the rename/cast in every downstream pipeline that loads the file.
///
/// Columns are transformed by position (never by name): `DataFrame::rename_many`
/// updates the cached schema but leaves `get_column_index` unable to resolve the
/// new names, so a subsequent `df.column(name)` would spuriously fail.
fn bridge_and_cast_small(
    df: polars::frame::DataFrame,
    src_headers: &[String],
    schema: &Schema,
) -> Result<polars::frame::DataFrame, Box<dyn std::error::Error>> {
    use polars::prelude::PlSmallStr;

    let height = df.height();
    let map_count = src_headers.len().min(schema.fields.len());
    let src_width = df.width();

    let mut out: Vec<polars::prelude::Column> = Vec::with_capacity(src_width);
    for (i, mut series) in df.columns().to_vec().into_iter().enumerate() {
        if i < map_count {
            let field = &schema.fields[i];
            let new_name = PlSmallStr::from(field.name.as_str());
            if series.name() != &new_name {
                series.rename(new_name);
            }
            if let Some(dt) = ir_col_to_dtype(&field.ty) {
                series = series.cast(&dt)?;
            }
        }
        out.push(series);
    }

    // Fields declared beyond the source column count have no data to bind to.
    // The lazy path surfaced this only at `collect()`; fail eagerly instead.
    if schema.fields.len() > src_width {
        return Err(format!(
            "schema field '{}' not found in source ({} columns)",
            schema.fields[src_width].name, src_width
        )
        .into());
    }

    polars::frame::DataFrame::new(height, out).map_err(Into::into)
}

// ── Type validation / Null handling ─────────────────────────────────────────
fn validate_schema_types(df: &polars::frame::DataFrame, label: &str, schema: &Schema) {
    for field in &schema.fields {
        let is_optional = field.ty.is_option();
        match df.column(&field.name) {
            Ok(series) => {
                let null_count = series.null_count();
                let dtype = series.dtype();
                if null_count > 0 && !is_optional {
                    eprintln!(
                        "[xazz WARN] Null 위반 [{}]: 필수 필드 '{}' ({:?}) 에 null {} 개 발견",
                        label, field.name, dtype, null_count
                    );
                }
            }
            Err(_) => {
                eprintln!(
                    "[xazz WARN] {} '{}' {}",
                    tr("schema field", "스키마 필드"),
                    field.name,
                    tr("not found in DataFrame", "를 DataFrame에서 찾을 수 없음")
                );
            }
        }
    }
}

// ── Loader — format dispatch, lazy/out-of-core (issue #52/#53) ─────────────
// Chooses the Polars reader by file extension and returns a **LazyFrame** so the
// scan stays out-of-core until the terminal `.collect()`:
//   .parquet/.pq  → LazyFrame::scan_parquet  (streaming, columnar)
//   .arrow/.ipc/.feather → LazyFrame::scan_ipc (streaming, columnar)
//   everything else → CSV: LazyFrame::scan_csv for UTF-8 (out-of-core),
//                     eager EUC-KR decode fallback (small Korean public data).
fn load_source_lazy(
    file_path: &str,
    options: &LoadOptions,
) -> Result<polars::prelude::LazyFrame, Box<dyn std::error::Error>> {
    // DuckDB/PostgreSQL URIs produce an eager in-memory result — wrap in LazyFrame.
    if parse_duckdb_uri(file_path).is_some() {
        let df = load_duckdb_as_df(file_path)?;
        return Ok(polars::prelude::IntoLazy::lazy(df));
    }
    if parse_postgres_uri(file_path).is_some() {
        let df = load_postgres_as_df(file_path)?;
        return Ok(polars::prelude::IntoLazy::lazy(df));
    }

    let ext = std::path::Path::new(file_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "parquet" | "pq" => load_parquet_lazy(file_path),
        "arrow" | "ipc" | "feather" => load_arrow_lazy(file_path),
        _ => {
            let raw_bytes = std::fs::read(file_path).map_err(|e| {
                if is_korean() {
                    format!("IO 에러: CSV 파일 읽기 실패 '{}' — {}", file_path, e)
                } else {
                    format!("IO error: failed to read CSV file '{}' — {}", file_path, e)
                }
            })?;
            // UTF-8 → true out-of-core scan_csv. Non-UTF-8 (EUC-KR/CP949) →
            // eager decode fallback (these files are small Korean public datasets).
            // `from_utf8` borrows the buffer so the common UTF-8 case avoids a
            // whole-file copy before handing the bytes to the eager decoder.
            if std::str::from_utf8(&raw_bytes).is_ok() {
                load_csv_lazy(file_path, options)
            } else {
                use polars::prelude::IntoLazy;
                let df = load_csv_as_df_from_bytes(raw_bytes, options)?;
                Ok(df.lazy())
            }
        }
    }
}

/// Eager format-dispatch loader — used for **small** sources where a full
/// in-memory read is cheap and avoids a second disk pass for null-validation
/// (issue #53 perf: small files load once, validate once, then wrap in lazy).
/// Also the entry point for the sanitization checks (issue #72, F3).
pub(crate) fn load_source_as_df(
    file_path: &str,
    options: &LoadOptions,
) -> Result<polars::frame::DataFrame, Box<dyn std::error::Error>> {
    // DuckDB/PostgreSQL source URIs are not file paths — handle before extension dispatch.
    if parse_duckdb_uri(file_path).is_some() {
        return load_duckdb_as_df(file_path);
    }
    if parse_postgres_uri(file_path).is_some() {
        return load_postgres_as_df(file_path);
    }

    let ext = std::path::Path::new(file_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "parquet" | "pq" => load_parquet_as_df(file_path),
        "arrow" | "ipc" | "feather" => load_arrow_as_df(file_path),
        _ => load_csv_as_df_from_file(file_path, options),
    }
}

/// Cache key for a small eager `load()` source: the file path plus the parse
/// options that affect the resulting frame.
type LoadCacheKey = (String, Option<u8>, Option<bool>);

/// Eager-loads a **small** source once per program run. Repeated `load()` calls
/// for the same file and options reuse the first materialized frame instead of
/// re-reading and re-parsing the file (regression: the benchmark's P2/P7 both
/// `load()` the same CSV, so it was scanned twice).
///
/// Only small sources use this path — large out-of-core sources are never
/// materialized here (see `execute_node`), preserving the streaming guarantee.
fn load_small_source_cached(
    cache: &mut HashMap<LoadCacheKey, polars::frame::DataFrame>,
    file_path: &str,
    options: &LoadOptions,
) -> Result<polars::frame::DataFrame, Box<dyn std::error::Error>> {
    let key = (file_path.to_string(), options.separator, options.has_header);
    if let Some(df) = cache.get(&key) {
        return Ok(df.clone());
    }
    let df = load_source_as_df(file_path, options)?;
    cache.insert(key, df.clone());
    Ok(df)
}

fn load_parquet_as_df(
    file_path: &str,
) -> Result<polars::frame::DataFrame, Box<dyn std::error::Error>> {
    use polars::prelude::{ParquetReader, SerReader};

    let file = std::fs::File::open(file_path).map_err(|e| {
        if is_korean() {
            format!("IO 에러: Parquet 파일 읽기 실패 '{}' — {}", file_path, e)
        } else {
            format!(
                "IO error: failed to read Parquet file '{}' — {}",
                file_path, e
            )
        }
    })?;
    let df = ParquetReader::new(file).finish().map_err(|e| {
        if is_korean() {
            format!("Parquet 읽기 실패 '{}' — {}", file_path, e)
        } else {
            format!("Parquet read failed '{}' — {}", file_path, e)
        }
    })?;
    Ok(df)
}

fn load_arrow_as_df(
    file_path: &str,
) -> Result<polars::frame::DataFrame, Box<dyn std::error::Error>> {
    use polars::prelude::{IpcReader, SerReader};

    let file = std::fs::File::open(file_path).map_err(|e| {
        if is_korean() {
            format!("IO 에러: Arrow 파일 읽기 실패 '{}' — {}", file_path, e)
        } else {
            format!(
                "IO error: failed to read Arrow file '{}' — {}",
                file_path, e
            )
        }
    })?;
    let df = IpcReader::new(file).finish().map_err(|e| {
        if is_korean() {
            format!("Arrow 읽기 실패 '{}' — {}", file_path, e)
        } else {
            format!("Arrow read failed '{}' — {}", file_path, e)
        }
    })?;
    Ok(df)
}

// ── DuckDB source connector (issue #56, Track A3) ───────────────────────────

/// Parses a `duckdb://` source URI into (db path, sql).
///
///   `load("duckdb://data.db?sql=SELECT * FROM t")`   → ("data.db", "SELECT …")
///   `load("duckdb://:memory:?sql=SELECT 1")`         → (":memory:", "SELECT 1")
///
/// Returns None when the path is not a DuckDB URI (ordinary file path).
fn parse_duckdb_uri(path: &str) -> Option<(String, String)> {
    if !path.starts_with("duckdb://") {
        return None;
    }
    let rest: &str = &path[9..]; // len("duckdb://") == 9
    // Split on the first `?sql=`.
    let q = rest.find('?')?;
    let db: &str = &rest[..q];
    let query: &str = &rest[q + 1..];
    if !query.starts_with("sql=") {
        return None;
    }
    Some((db.to_string(), query[4..].to_string()))
}

/// Loads a DuckDB query result as a Polars DataFrame (eager).
///
/// Runs the SQL against a DuckDB in-memory or file-backed database and reads the
/// result row-by-row through `ValueRef` (type-tagged), then builds a Polars
/// DataFrame column by column. The `COPY (...) TO parquet` interchange path
/// segfaults in this bundled duckdb build, so it is avoided entirely.
fn load_duckdb_as_df(uri: &str) -> Result<polars::frame::DataFrame, Box<dyn std::error::Error>> {
    let Some((db, sql)) = parse_duckdb_uri(uri) else {
        return Err(format!("invalid DuckDB URI: '{uri}'").into());
    };

    // In-memory (`:memory:`) combined with `COPY (...)` segfaulted in duckdb
    // 1.10505, so an ephemeral on-disk DB file is used for the in-memory case.
    let ephemeral_db = db == ":memory:" || db.is_empty();
    let tmp_db = std::env::temp_dir().join(format!(
        "xazz_duckdb_{}_{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let db_str: &str = if ephemeral_db {
        tmp_db.to_str().unwrap_or("")
    } else {
        db.as_str()
    };
    let conn = duckdb::Connection::open(std::path::Path::new(&db_str)).map_err(|e| {
        if is_korean() {
            format!("DuckDB 연결 실패 '{}' — {}", db, e)
        } else {
            format!("failed to open DuckDB '{}' — {}", db, e)
        }
    })?;

    // Read the result row-by-row via ValueRef (type-tagged), then build a Polars
    // DataFrame column by column. `COPY (...)` TO parquet segfaulted in this
    // bundled duckdb build, so we avoid the file-interchange path entirely.
    let mut stmt = conn.prepare(&sql).map_err(|e| {
        if is_korean() {
            format!("DuckDB SQL 준비 실패: {}", e)
        } else {
            format!("failed to prepare DuckDB SQL: {}", e)
        }
    })?;
    // NOTE: column_count/column_name are only valid after the statement has been
    // executed, so the query() call below must come first.
    let mut rows = stmt.query(()).map_err(|e| {
        if is_korean() {
            format!("DuckDB 쿼리 실패: {}", e)
        } else {
            format!("DuckDB query failed: {}", e)
        }
    })?;
    let stmt_ref = rows.as_ref().unwrap();
    let column_names: Vec<String> = (0..stmt_ref.column_count())
        .map(|i| {
            stmt_ref
                .column_name(i)
                .map(|s| s.as_str())
                .unwrap_or("")
                .to_string()
        })
        .collect();
    let n_cols = column_names.len();

    // Column-wise cell buffers (dynamically typed — a column may mix types).
    #[derive(Clone)]
    enum DCell {
        Int(i64),
        Float(f64),
        Str(String),
    }
    let mut cells: Vec<Vec<Option<DCell>>> = vec![Vec::new(); n_cols];

    while let Some(row) = rows.next().map_err(|e| {
        if is_korean() {
            format!("DuckDB 행 읽기 실패: {}", e)
        } else {
            format!("failed to read DuckDB row: {}", e)
        }
    })? {
        for (i, col) in cells.iter_mut().enumerate() {
            use duckdb::types::ValueRef;
            let v = row.get_ref(i).map_err(|e| {
                if is_korean() {
                    format!("DuckDB 값 읽기 실패 (컬럼 {}): {}", i, e)
                } else {
                    format!("failed to read DuckDB value: {}", e)
                }
            })?;
            let cell = match v {
                ValueRef::Null => None,
                ValueRef::TinyInt(x) => Some(DCell::Int(x as i64)),
                ValueRef::SmallInt(x) => Some(DCell::Int(x as i64)),
                ValueRef::Int(x) => Some(DCell::Int(x as i64)),
                ValueRef::BigInt(x) => Some(DCell::Int(x)),
                ValueRef::UTinyInt(x) => Some(DCell::Int(x as i64)),
                ValueRef::USmallInt(x) => Some(DCell::Int(x as i64)),
                ValueRef::UInt(x) => Some(DCell::Int(x as i64)),
                ValueRef::UBigInt(x) => Some(DCell::Int(x as i64)),
                ValueRef::Float(x) => Some(DCell::Float(x as f64)),
                ValueRef::Double(x) => Some(DCell::Float(x)),
                ValueRef::Decimal(d) => {
                    let txt = d.to_string();
                    match txt.parse::<f64>() {
                        Ok(f) => Some(DCell::Float(f)),
                        Err(_) => Some(DCell::Str(txt)),
                    }
                }
                ValueRef::Date32(x) => Some(DCell::Int(x as i64)),
                ValueRef::Timestamp(_, x) => Some(DCell::Int(x)),
                ValueRef::Text(bytes) => {
                    Some(DCell::Str(String::from_utf8_lossy(bytes).to_string()))
                }
                _ => Some(DCell::Str("value".to_string())),
            };
            col.push(cell);
        }
    }

    // Materialize each column into a typed Polars Series. The effective column
    // type is: Float if any cell is Float (ints coerce), else Str if any cell is
    // Str, else Int (or all-null → Str).
    let n_rows = cells.iter().map(|c| c.len()).max().unwrap_or(0);
    let mut df = polars::frame::DataFrame::empty();
    for i in 0..n_cols {
        let name = polars::prelude::PlSmallStr::from(column_names[i].as_str());
        let has_float = cells[i]
            .iter()
            .flatten()
            .any(|c| matches!(c, DCell::Float(_)));
        let has_str = cells[i]
            .iter()
            .flatten()
            .any(|c| matches!(c, DCell::Str(_)));

        if has_float {
            let vals: Vec<Option<f64>> = (0..n_rows)
                .map(|r| match cells[i].get(r).and_then(|c| c.as_ref()) {
                    Some(DCell::Float(x)) => Some(*x),
                    Some(DCell::Int(x)) => Some(*x as f64),
                    Some(DCell::Str(_)) => None,
                    None => None,
                })
                .collect();
            let col = polars::prelude::Column::new(name, vals);
            df.with_column(col)
                .map_err(|e| format!("failed to add DuckDB column '{}': {}", column_names[i], e))?;
        } else if has_str {
            let vals: Vec<Option<String>> = (0..n_rows)
                .map(|r| match cells[i].get(r).and_then(|c| c.as_ref()) {
                    Some(DCell::Str(x)) => Some(x.clone()),
                    Some(DCell::Int(x)) => Some(x.to_string()),
                    Some(DCell::Float(x)) => Some(x.to_string()),
                    None => None,
                })
                .collect();
            let col = polars::prelude::Column::new(name, vals);
            df.with_column(col)
                .map_err(|e| format!("failed to add DuckDB column '{}': {}", column_names[i], e))?;
        } else {
            let vals: Vec<Option<i64>> = (0..n_rows)
                .map(|r| match cells[i].get(r).and_then(|c| c.as_ref()) {
                    Some(DCell::Int(x)) => Some(*x),
                    _ => None,
                })
                .collect();
            let col = polars::prelude::Column::new(name, vals);
            df.with_column(col)
                .map_err(|e| format!("failed to add DuckDB column '{}': {}", column_names[i], e))?;
        }
    }

    if ephemeral_db {
        let _ = std::fs::remove_file(&tmp_db);
    }
    Ok(df)
}

// ── PostgreSQL source connector (issue #54, Track A3) ────────────────────────

/// Parses a `postgres://` source URI into (connect-params, sql).
///
///   `load("postgres://user:pass@localhost:5432/mydb?sql=SELECT 1 AS a")`
///     → ("postgres://user:pass@localhost:5432/mydb", "SELECT 1 AS a")
///
/// The `?sql=` query parameter is the SQL text; all other query parameters are
/// left intact for the connection string. Returns None for non-postgres paths.
fn parse_postgres_uri(path: &str) -> Option<(String, String)> {
    if !path.starts_with("postgres://") {
        return None;
    }
    // Find `?sql=` (first query param) or `&sql=` (subsequent param).
    let find = path.find("?sql=").or_else(|| path.find("&sql="))?;
    let q = find;
    let conn: &str = &path[..q];
    let sql: &str = &path[q + 5..];
    Some((conn.to_string(), sql.to_string()))
}

/// A cell read from a PostgreSQL row, tagged with the narrowed Rust type.
#[derive(Clone)]
enum PgCell {
    Int(i64),
    Float(f64),
    Str(String),
}

/// Quotes a SQL identifier for a generated projection.
fn pg_quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Parses a PostgreSQL text rendering into a cell, guided by the column's
/// declared type. Numeric-looking types that fail to parse stay as strings so no
/// value is silently dropped.
fn pg_parse_text(ty: &postgres::types::Type, s: &str) -> PgCell {
    use postgres::types::Type;
    if *ty == Type::INT2 || *ty == Type::INT4 || *ty == Type::INT8 || *ty == Type::OID {
        if let Ok(v) = s.parse::<i64>() {
            return PgCell::Int(v);
        }
    } else if *ty == Type::FLOAT4 || *ty == Type::FLOAT8 || *ty == Type::NUMERIC {
        if let Ok(v) = s.parse::<f64>() {
            return PgCell::Float(v);
        }
    } else if *ty == Type::BOOL {
        return PgCell::Str(if s == "t" { "true" } else { "false" }.to_string());
    }
    PgCell::Str(s.to_string())
}

/// Reads one cell using the Rust type that matches the column's PostgreSQL OID.
/// `postgres-types` matches `FromSql` strictly by OID, so each branch must use
/// the exact width (INT2→i16, INT4→i32, FLOAT4→f32, …) or the read returns NULL.
fn pg_read_typed(row: &postgres::Row, i: usize, ty: &postgres::types::Type) -> Option<PgCell> {
    use postgres::types::Type;
    if *ty == Type::INT2 {
        return row
            .try_get::<usize, Option<i16>>(i)
            .ok()
            .flatten()
            .map(|v| PgCell::Int(v as i64));
    }
    if *ty == Type::INT4 {
        return row
            .try_get::<usize, Option<i32>>(i)
            .ok()
            .flatten()
            .map(|v| PgCell::Int(v as i64));
    }
    if *ty == Type::INT8 {
        return row
            .try_get::<usize, Option<i64>>(i)
            .ok()
            .flatten()
            .map(PgCell::Int);
    }
    if *ty == Type::OID {
        return row
            .try_get::<usize, Option<u32>>(i)
            .ok()
            .flatten()
            .map(|v| PgCell::Int(v as i64));
    }
    if *ty == Type::FLOAT4 {
        return row
            .try_get::<usize, Option<f32>>(i)
            .ok()
            .flatten()
            .map(|v| PgCell::Float(v as f64));
    }
    if *ty == Type::FLOAT8 {
        return row
            .try_get::<usize, Option<f64>>(i)
            .ok()
            .flatten()
            .map(PgCell::Float);
    }
    if *ty == Type::BOOL {
        return row
            .try_get::<usize, Option<bool>>(i)
            .ok()
            .flatten()
            .map(|v| PgCell::Str(if v { "true" } else { "false" }.to_string()));
    }
    // Fallback for types without a dedicated branch (e.g. NUMERIC, DATE): try the
    // common widths before giving up.
    if let Ok(Some(v)) = row.try_get::<usize, Option<i64>>(i) {
        return Some(PgCell::Int(v));
    }
    if let Ok(Some(v)) = row.try_get::<usize, Option<f64>>(i) {
        return Some(PgCell::Float(v));
    }
    if let Ok(Some(v)) = row.try_get::<usize, Option<&str>>(i) {
        return Some(PgCell::Str(v.to_string()));
    }
    None
}

/// Loads a PostgreSQL query result as a Polars DataFrame (eager).
///
/// Connects over TCP (NoTls by default) using the `postgres` crate, runs the
/// SQL, and converts each row's typed values into Polars columns.
///
/// Values are read through a `::text` projection and parsed by each column's
/// declared PostgreSQL type. This is deliberate: `postgres-types` matches
/// `FromSql` strictly by OID (`i64` only accepts INT8, `f64` only FLOAT8), so a
/// direct typed read silently yields NULL for INT2/INT4/FLOAT4/NUMERIC — the
/// exact types a bare `SELECT 1` / `SELECT 1.5` produces. When the query is not
/// wrappable as a subquery (e.g. a non-SELECT statement) it falls back to a
/// typed direct read via `pg_read_typed`.
fn load_postgres_as_df(uri: &str) -> Result<polars::frame::DataFrame, Box<dyn std::error::Error>> {
    use postgres::types::Type;
    use postgres::{Client, NoTls};

    let Some((conn, sql)) = parse_postgres_uri(uri) else {
        return Err(format!("invalid PostgreSQL URI: '{uri}'").into());
    };

    let mut client = Client::connect(&conn, NoTls).map_err(|e| {
        if is_korean() {
            format!("PostgreSQL 연결 실패 '{}' — {}", conn, e)
        } else {
            format!("failed to connect to PostgreSQL '{}' — {}", conn, e)
        }
    })?;

    // Learn the result shape (names + declared types) without executing.
    let stmt = client.prepare(&sql).map_err(|e| {
        if is_korean() {
            format!("PostgreSQL 쿼리 실패: {}", e)
        } else {
            format!("PostgreSQL query failed: {}", e)
        }
    })?;
    let col_meta: Vec<(String, Type)> = stmt
        .columns()
        .iter()
        .map(|c| (c.name().to_string(), c.type_().clone()))
        .collect();
    let n_cols = col_meta.len();
    drop(stmt);

    // Preferred path: project every column to text, then parse by declared type.
    let trimmed = sql.trim().trim_end_matches(';').trim();
    let wrapped = format!(
        "SELECT {} FROM ({}) AS _xazz_src",
        col_meta
            .iter()
            .map(|(name, _)| format!("{}::text", pg_quote_ident(name)))
            .collect::<Vec<_>>()
            .join(", "),
        trimmed
    );
    let (rows, as_text) = match client.query(&wrapped, &[]) {
        Ok(rows) => (rows, true),
        // Non-SELECT statements (or unnamed/duplicate output columns) are not
        // wrappable as a subquery — fall back to a typed direct read.
        Err(_) => (
            client.query(&sql, &[]).map_err(|e| {
                if is_korean() {
                    format!("PostgreSQL 쿼리 실패: {}", e)
                } else {
                    format!("PostgreSQL query failed: {}", e)
                }
            })?,
            false,
        ),
    };

    if rows.is_empty() {
        return Ok(polars::frame::DataFrame::empty());
    }

    let column_names: Vec<String> = col_meta.iter().map(|(n, _)| n.clone()).collect();

    // Per-column cell buffers (dynamically typed).
    let mut cells: Vec<Vec<Option<PgCell>>> = vec![Vec::new(); n_cols];

    for row in &rows {
        for i in 0..n_cols {
            let cell = if as_text {
                match row.try_get::<usize, Option<String>>(i) {
                    Ok(Some(s)) => Some(pg_parse_text(&col_meta[i].1, &s)),
                    _ => None,
                }
            } else {
                pg_read_typed(row, i, &col_meta[i].1)
            };
            cells[i].push(cell);
        }
    }

    // Materialize each column into a typed Polars Series.
    let n_rows = rows.len();
    let mut df = polars::frame::DataFrame::empty();
    for i in 0..n_cols {
        let name = polars::prelude::PlSmallStr::from(column_names[i].as_str());
        let has_float = cells[i]
            .iter()
            .flatten()
            .any(|c| matches!(c, PgCell::Float(_)));
        let has_str = cells[i]
            .iter()
            .flatten()
            .any(|c| matches!(c, PgCell::Str(_)));

        if has_float {
            let vals: Vec<Option<f64>> = (0..n_rows)
                .map(|r| match cells[i].get(r).and_then(|c| c.as_ref()) {
                    Some(PgCell::Float(x)) => Some(*x),
                    Some(PgCell::Int(x)) => Some(*x as f64),
                    Some(PgCell::Str(_)) => None,
                    None => None,
                })
                .collect();
            let col = polars::prelude::Column::new(name, vals);
            df.with_column(col).map_err(|e| {
                format!(
                    "failed to add PostgreSQL column '{}': {}",
                    column_names[i], e
                )
            })?;
        } else if has_str {
            let vals: Vec<Option<String>> = (0..n_rows)
                .map(|r| match cells[i].get(r).and_then(|c| c.as_ref()) {
                    Some(PgCell::Str(x)) => Some(x.clone()),
                    Some(PgCell::Int(x)) => Some(x.to_string()),
                    Some(PgCell::Float(x)) => Some(x.to_string()),
                    None => None,
                })
                .collect();
            let col = polars::prelude::Column::new(name, vals);
            df.with_column(col).map_err(|e| {
                format!(
                    "failed to add PostgreSQL column '{}': {}",
                    column_names[i], e
                )
            })?;
        } else {
            let vals: Vec<Option<i64>> = (0..n_rows)
                .map(|r| match cells[i].get(r).and_then(|c| c.as_ref()) {
                    Some(PgCell::Int(x)) => Some(*x),
                    _ => None,
                })
                .collect();
            let col = polars::prelude::Column::new(name, vals);
            df.with_column(col).map_err(|e| {
                format!(
                    "failed to add PostgreSQL column '{}': {}",
                    column_names[i], e
                )
            })?;
        }
    }
    Ok(df)
}

fn load_parquet_lazy(
    file_path: &str,
) -> Result<polars::prelude::LazyFrame, Box<dyn std::error::Error>> {
    use polars::prelude::{LazyFrame, PlRefPath, ScanArgsParquet};

    LazyFrame::scan_parquet(PlRefPath::new(file_path), ScanArgsParquet::default())
        .map_err(|e| {
            if is_korean() {
                format!("Parquet 읽기 실패 '{}' — {}", file_path, e)
            } else {
                format!("Parquet read failed '{}' — {}", file_path, e)
            }
        })
        .map_err(Into::into)
}

fn load_arrow_lazy(
    file_path: &str,
) -> Result<polars::prelude::LazyFrame, Box<dyn std::error::Error>> {
    use polars::io::ipc::IpcScanOptions;
    use polars::lazy::dsl::UnifiedScanArgs;
    use polars::prelude::{LazyFrame, PlRefPath};

    LazyFrame::scan_ipc(
        PlRefPath::new(file_path),
        IpcScanOptions::default(),
        UnifiedScanArgs::default(),
    )
    .map_err(|e| {
        if is_korean() {
            format!("Arrow 읽기 실패 '{}' — {}", file_path, e)
        } else {
            format!("Arrow read failed '{}' — {}", file_path, e)
        }
    })
    .map_err(Into::into)
}

/// Out-of-core CSV scan for UTF-8 files. Streams row batches from disk instead
/// of materializing the whole file; null normalization mirrors load_csv_as_df.
fn load_csv_lazy(
    file_path: &str,
    options: &LoadOptions,
) -> Result<polars::prelude::LazyFrame, Box<dyn std::error::Error>> {
    use polars::prelude::{LazyCsvReader, LazyFileListReader, NullValues, PlRefPath, PlSmallStr};

    let null_strings: Vec<PlSmallStr> = vec![
        "".into(),
        " ".into(),
        "-".into(),
        "점검중".into(),
        "N/A".into(),
    ];

    let mut reader = LazyCsvReader::new(PlRefPath::new(file_path))
        .with_infer_schema_length(Some(SCHEMA_INFERENCE_ROWS));
    if let Some(has_header) = options.has_header {
        reader = reader.with_has_header(has_header);
    }
    if let Some(separator) = options.separator {
        reader = reader.with_separator(separator);
    }

    reader
        .map_parse_options(move |p| {
            p.with_null_values(Some(NullValues::AllColumns(null_strings.clone())))
        })
        .finish()
        .map_err(|e| {
            if is_korean() {
                format!("CSV 읽기 실패 '{}' — {}", file_path, e)
            } else {
                format!("CSV read failed '{}' — {}", file_path, e)
            }
        })
        .map_err(Into::into)
}

/// Threshold (bytes) above which the eager schema null-validation collect is
/// skipped, keeping large sources out-of-core (issue #53).
const SMALL_SOURCE_BYTES: u64 = 32 * 1024 * 1024;

fn source_is_small(file_path: &str) -> bool {
    // DuckDB/PostgreSQL URIs are not files — treat as eager (in-memory result).
    if parse_duckdb_uri(file_path).is_some() {
        return true;
    }
    if parse_postgres_uri(file_path).is_some() {
        return true;
    }
    std::fs::metadata(file_path)
        .map(|m| m.len() <= SMALL_SOURCE_BYTES)
        .unwrap_or(true)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamingMode {
    Auto,
    On,
    Off,
}

impl StreamingMode {
    fn parse(value: Option<&str>) -> Result<Self, Box<dyn std::error::Error>> {
        match value {
            None => Ok(Self::Auto),
            Some(v) if v.eq_ignore_ascii_case("auto") => Ok(Self::Auto),
            Some(v) if v == "1" || v.eq_ignore_ascii_case("true") => Ok(Self::On),
            Some(v) if v == "0" || v.eq_ignore_ascii_case("false") => Ok(Self::Off),
            Some(v) => Err(format!(
                "invalid XAZZ_STREAMING value {v:?}; expected 1, true, 0, false, or auto"
            )
            .into()),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

/// 한 번 선택한 수집 경로의 오류는 그대로 반환하고 다른 엔진으로 재시도하지 않는다.
/// 성공 마커는 런타임이 완료한 collect 호출만 나타낸다. Polars 내부의 모든
/// 연산 노드가 스트리밍으로 실행되었거나 메모리 상한이 보장된다는 뜻은 아니다.
fn collect_selected<T, E>(
    requested: StreamingMode,
    source_is_large: bool,
    collect: impl FnOnce(bool) -> Result<T, E>,
    emit_success: impl FnOnce(serde_json::Value),
) -> Result<T, E> {
    let streaming = match requested {
        StreamingMode::Auto => source_is_large,
        StreamingMode::On => true,
        StreamingMode::Off => false,
    };
    let output = collect(streaming)?;
    emit_success(serde_json::json!({
        "requested": requested.as_str(),
        "engine": if streaming { "streaming" } else { "in-memory" },
        "status": "ok",
    }));
    Ok(output)
}

fn collect_lazy_with_mode(
    lf: polars::prelude::LazyFrame,
    source_is_large: bool,
    requested: StreamingMode,
    emit_success: impl FnOnce(serde_json::Value),
) -> Result<polars::frame::DataFrame, Box<dyn std::error::Error>> {
    use polars::lazy::dsl::Engine;

    collect_selected(
        requested,
        source_is_large,
        |streaming| {
            if streaming {
                lf.collect_with_engine(Engine::Streaming)
            } else {
                lf.collect()
            }
            .map_err(Into::into)
        },
        emit_success,
    )
}

fn validate_polars_streaming_overrides(
    auto: Option<&std::ffi::OsStr>,
    force: Option<&std::ffi::OsStr>,
) -> Result<(), Box<dyn std::error::Error>> {
    for (name, value) in [
        ("POLARS_AUTO_NEW_STREAMING", auto),
        ("POLARS_FORCE_NEW_STREAMING", force),
    ] {
        if value == Some(std::ffi::OsStr::new("1")) {
            return Err(format!(
                "{name}=1 overrides XAZZ_STREAMING engine selection; unset {name} before collecting"
            )
            .into());
        }
    }
    Ok(())
}

/// 자동 모드에서는 큰 입력에 스트리밍을, 작은 입력에 기본 메모리 수집을 사용한다.
fn collect_lazy(
    lf: polars::prelude::LazyFrame,
    source_is_large: bool,
) -> Result<polars::frame::DataFrame, Box<dyn std::error::Error>> {
    // Polars의 별도 환경 설정은 명시한 엔진을 우회하거나 내부 재시도를 허용한다.
    // 값을 조용히 지우지 않고 수집 전에 충돌을 보고한다.
    validate_polars_streaming_overrides(
        std::env::var_os("POLARS_AUTO_NEW_STREAMING").as_deref(),
        std::env::var_os("POLARS_FORCE_NEW_STREAMING").as_deref(),
    )?;
    let requested = match std::env::var("XAZZ_STREAMING") {
        Ok(v) => StreamingMode::parse(Some(&v))?,
        Err(std::env::VarError::NotPresent) => StreamingMode::Auto,
        Err(e) => return Err(format!("invalid XAZZ_STREAMING: {e}").into()),
    };
    let diagnostics = std::env::var("XAZZ_COLLECT_DIAGNOSTICS").as_deref() == Ok("1");
    collect_lazy_with_mode(lf, source_is_large, requested, |marker| {
        if diagnostics {
            println!("[xazz:collect] {marker}");
        }
    })
}

// ── CSV loader (automatic encoding handling + dirty-data null normalization) ──
fn load_csv_as_df_from_bytes(
    raw_bytes: Vec<u8>,
    options: &LoadOptions,
) -> Result<polars::frame::DataFrame, Box<dyn std::error::Error>> {
    use polars::prelude::{CsvParseOptions, CsvReadOptions, NullValues, SerReader};
    use std::io::Cursor;

    let utf8_string = match String::from_utf8(raw_bytes) {
        Ok(s) => s,
        Err(e) => {
            // Reuse the failed conversion's buffer instead of cloning it.
            let bytes = e.into_bytes();
            use encoding_rs::EUC_KR;
            let (cow, _encoding_used, _had_errors) = EUC_KR.decode(&bytes);
            cow.into_owned()
        }
    };

    let null_vals = NullValues::AllColumns(vec![
        "".into(),
        " ".into(),
        "-".into(),
        "점검중".into(),
        "N/A".into(),
    ]);

    let mut parse_opts = CsvParseOptions::default().with_null_values(Some(null_vals));
    if let Some(separator) = options.separator {
        parse_opts = parse_opts.with_separator(separator);
    }

    let mut read_opts = CsvReadOptions::default()
        .with_infer_schema_length(Some(SCHEMA_INFERENCE_ROWS))
        .with_parse_options(parse_opts);
    if let Some(has_header) = options.has_header {
        read_opts = read_opts.with_has_header(has_header);
    }

    let cursor = Cursor::new(utf8_string.into_bytes());
    let df = read_opts.into_reader_with_file_handle(cursor).finish()?;

    Ok(df)
}

fn load_csv_as_df_from_file(
    file_path: &str,
    options: &LoadOptions,
) -> Result<polars::frame::DataFrame, Box<dyn std::error::Error>> {
    let raw_bytes = std::fs::read(file_path).map_err(|e| {
        if is_korean() {
            format!("IO 에러: CSV 파일 읽기 실패 '{}' — {}", file_path, e)
        } else {
            format!("IO error: failed to read CSV file '{}' — {}", file_path, e)
        }
    })?;
    load_csv_as_df_from_bytes(raw_bytes, options)
}

// ── Single pipeline node execution (consumes Typed IR) ──────────────────
//
// Consumes the type-checker's PipelineNode once instead of interpreting the raw AST,
// branching into data (lower::lower_data)/ML (dl::train/predict)/side (chart/dp).
fn execute_node(
    node: &PipelineNode,
    symbol_table: &HashMap<String, polars::frame::DataFrame>,
    model_registry: &HashMap<String, Vec<LayerKind>>,
    model_table: &mut HashMap<String, crate::dl::TrainedModel>,
    dp_budget: &mut crate::dp::PrivacyBudget,
    source_cache: &mut HashMap<LoadCacheKey, polars::frame::DataFrame>,
) -> Result<Option<polars::frame::DataFrame>, Box<dyn std::error::Error>> {
    use polars::prelude::IntoLazy;

    let (mut lf, _schema_opt, source_is_large): (
        polars::prelude::LazyFrame,
        Option<&Schema>,
        bool,
    ) = match &node.source {
        Source::Load {
            file_path,
            schema,
            options,
        } => {
            let is_large = !source_is_small(file_path);

            if !is_large {
                // ── Small source → eager fast path (issue #53) ──────────────────
                // Read the file once via the format-dispatched eager loader, then
                // bridge/cast + validate **eagerly** on that frame. The previous
                // code wrapped it in a LazyFrame and re-`collect()`ed the whole
                // frame solely to validate types — a redundant full materialization
                // (small-scale bench: the load path dominates pipeline_ms).
                let df_raw = load_small_source_cached(source_cache, file_path, options)?;
                let src_headers: Vec<String> = df_raw
                    .get_column_names()
                    .iter()
                    .map(|s| s.to_string())
                    .collect();
                match schema {
                    Some(fields) => {
                        let df = bridge_and_cast_small(df_raw, &src_headers, fields)?;
                        validate_schema_types(&df, file_path, fields);
                        (df.lazy(), schema.as_ref(), false)
                    }
                    None => (df_raw.lazy(), None, false),
                }
            } else {
                // ── Large source → lazy out-of-core scan (issue #53) ────────────
                // Source stays a LazyFrame until the terminal collect; large files
                // are never fully materialized upfront. Schema null-validation's
                // eager collect is skipped (it would defeat out-of-core).
                let mut lf_raw = load_source_lazy(file_path, options)?;
                let src_headers: Vec<String> = lf_raw
                    .collect_schema()
                    .map_err(|e| format!("schema inference failed for '{}' — {}", file_path, e))?
                    .iter_names()
                    .map(|n| n.to_string())
                    .collect();
                let lf_bridged = match schema {
                    Some(fields) => {
                        let lf_renamed = apply_dynamic_bridge(lf_raw, &src_headers, fields);
                        apply_schema_cast(lf_renamed, fields)
                    }
                    None => lf_raw,
                };
                (lf_bridged, schema.as_ref(), true)
            }
        }
        Source::Ref { var } => match symbol_table.get(var.as_str()) {
            Some(df) => (df.clone().lazy(), None, false),
            None => {
                return Err(format!(
                    "변수 에러: 미선언 변수 '{}' 참조. 이전 파이프라인에서 먼저 선언하세요.",
                    var
                )
                .into());
            }
        },
    };

    let mut pending_group: Option<String> = None;

    for step in &node.steps {
        match step {
            IrStep::Data(op) => {
                crate::lower::lower_data(op, &mut lf, symbol_table, &mut pending_group)?;
            }
            IrStep::ML(MLOp::Train { model, config }) => {
                let snapshot = lf.clone().collect()?;
                let layers = model_registry.get(model.as_str()).cloned().ok_or_else(|| {
                    if is_korean() {
                        format!(
                            "모델 블록 '{model}' 을 찾을 수 없습니다. 먼저 `model {model} {{ ... }}` 로 선언하세요."
                        )
                    } else {
                        format!(
                            "model block '{model}' was not found. Declare it first with `model {model} {{ ... }}`."
                        )
                    }
                })?;
                let trained = if config.is_sweep() {
                    let (trained, sweep_report) = crate::backend::active()
                        .sweep(&snapshot, model, &layers, config)
                        .map_err(|e| format!("{}: {e}", tr("training failed", "학습 실패")))?;
                    print_sweep_report(&sweep_report);
                    let sweep_json = serde_json::json!({
                        "type": "sweep_stmt",
                        "success": true,
                        "model_name": model,
                        "report": serde_json::to_value(&sweep_report).unwrap_or_default(),
                    });
                    println!(
                        "[xazz:sweep] {}",
                        serde_json::to_string(&sweep_json).unwrap_or_default()
                    );
                    trained
                } else {
                    crate::backend::active()
                        .train(&snapshot, model, &layers, config)
                        .map_err(|e| format!("{}: {e}", tr("training failed", "학습 실패")))?
                };
                print_train_report(&trained);

                let source_var = node.name.clone().unwrap_or_else(|| match &node.source {
                    Source::Ref { var } => var.clone(),
                    Source::Load { .. } => String::new(),
                });
                let train_json = serde_json::json!({
                    "type": "train_stmt",
                    "success": true,
                    "source_var": source_var,
                    "model_name": model,
                    "report": serde_json::to_value(&trained.report).unwrap_or_default(),
                });
                println!(
                    "[xazz:train] {}",
                    serde_json::to_string(&train_json).unwrap_or_default()
                );

                if node.yields_model
                    && let Some(vname) = &node.name
                {
                    model_table.insert(vname.clone(), trained);
                }
                return Ok(None);
            }
            IrStep::ML(MLOp::Predict { model, as_col }) => {
                // Prefer the model trained earlier in this run; otherwise fall
                // back to the checkpoint written by a previous run, treating the
                // argument as a declared model name (issue #165).
                let loaded: Option<crate::dl::TrainedModel> = if model_table
                    .contains_key(model.as_str())
                {
                    None
                } else if let Some(layers) = model_registry.get(model.as_str()) {
                    Some(crate::dl::load_checkpoint_model(model, layers)?)
                } else {
                    return Err(if is_korean() {
                            format!(
                                "모델 '{model}' 을(를) 찾을 수 없습니다. `v {model} = ... |> train(...)` 로 학습하거나, `model {model} {{ ... }}` 를 선언하고 이전 실행의 `checkpoints/{model}.json` 을 준비하세요."
                            )
                        } else {
                            format!(
                                "model '{model}' was not found. Train it with `v {model} = ... |> train(...)`, or declare `model {model} {{ ... }}` and provide `checkpoints/{model}.json` from a previous run."
                            )
                        }
                        .into());
                };
                let trained: &crate::dl::TrainedModel = match model_table.get(model.as_str()) {
                    Some(t) => t,
                    None => loaded.as_ref().expect("loaded when not in model_table"),
                };
                let snapshot = lf.clone().collect()?;
                let (out, embedding) = crate::backend::active()
                    .predict_with_diagnostics(trained, &snapshot, as_col.as_deref())
                    .map_err(|e| format!("{}: {e}", tr("prediction failed", "예측 실패")))?;
                eprintln!(
                    "[xazz] Predict '{}' {}: {} ({} {})",
                    model,
                    tr("done", "완료"),
                    tr("prediction column added", "예측 컬럼 추가"),
                    out.height(),
                    tr("rows", "행")
                );
                // Structured embedding-input diagnostics for `--json` (D3 predict
                // follow-up); mirrors the `[xazz:train]` report shape.
                let predict_json = serde_json::json!({
                    "type": "predict_stmt",
                    "success": true,
                    "model_name": model,
                    "report": serde_json::to_value(embedding).unwrap_or_default(),
                });
                println!(
                    "[xazz:predict] {}",
                    serde_json::to_string(&predict_json).unwrap_or_default()
                );
                lf = out.lazy();
            }
            IrStep::Side(SideOp::Chart(config)) => {
                let snapshot = lf.clone().collect()?;
                let spec = build_chart_spec(config, &snapshot)?;
                // Single-line self-contained marker — keeps the parser intact even if
                // newlines/emoji would break the JSON. (Previously: marker and JSON spanned two lines)
                println!("[xazz:chart] {}", serde_json::to_string(&spec)?);

                let safe_base = node.name.clone().unwrap_or_else(|| match &node.source {
                    Source::Ref { var } => var.clone(),
                    Source::Load { .. } => format!("chart_{}", node.id + 1),
                });
                let safe_name: String = safe_base
                    .chars()
                    .map(|c| {
                        if c.is_alphanumeric() || c == '_' || c == '-' {
                            c
                        } else {
                            '_'
                        }
                    })
                    .collect();
                let html_path = format!("{}_chart.html", safe_name);
                match write_chart_html(&spec, &html_path) {
                    Ok(_) => {
                        println!(
                            "[xazz] 📊 {} HTML: {}",
                            tr("chart generated", "차트 HTML 생성"),
                            html_path
                        );
                        #[cfg(target_os = "windows")]
                        let _ = std::process::Command::new("cmd")
                            .args(["/c", "start", "", &html_path])
                            .spawn();
                        #[cfg(target_os = "macos")]
                        let _ = std::process::Command::new("open").arg(&html_path).spawn();
                        #[cfg(target_os = "linux")]
                        let _ = std::process::Command::new("xdg-open")
                            .arg(&html_path)
                            .spawn();
                    }
                    Err(e) => {
                        eprintln!(
                            "[xazz] ⚠️  {}: {}",
                            tr("chart HTML generation failed", "차트 HTML 생성 실패"),
                            e
                        );
                    }
                }

                eprintln!(
                    "[xazz] Chart '{}' done: {} {}",
                    config.chart_type.as_str(),
                    snapshot.height(),
                    tr("rows", "행")
                );
                lf = snapshot.lazy();
            }
            IrStep::Side(SideOp::WithDp(args)) => {
                // 1) Collect the pipeline so far, then apply output perturbation
                let snapshot = lf.clone().collect()?;
                let (noised, report) = crate::dp::apply_dp(&snapshot, args)?;

                // 2) Deduct budget only after noise injection succeeds (atomic composition accounting).
                //    - Injecting noise into k columns is k independent mechanisms, so bill as k·ε.
                //    - If apply_dp fails, the budget is untouched (no ε spent on failure).
                let delta = args.delta.unwrap_or(crate::dp::DEFAULT_DELTA);
                dp_budget.spend_n(
                    args.mechanism,
                    args.epsilon,
                    delta,
                    report.noised_columns.len(),
                )?;

                let mut dp_json =
                    serde_json::to_value(&report).unwrap_or_else(|_| serde_json::json!({}));
                if let Some(obj) = dp_json.as_object_mut() {
                    obj.insert("budget_spent".into(), serde_json::json!(dp_budget.spent()));
                    obj.insert("budget_total".into(), serde_json::json!(dp_budget.total()));
                    obj.insert(
                        "budget_spent_delta".into(),
                        serde_json::json!(dp_budget.spent_delta()),
                    );
                    obj.insert(
                        "budget_total_delta".into(),
                        serde_json::json!(dp_budget.total_delta()),
                    );
                    obj.insert(
                        "query_count".into(),
                        serde_json::json!(dp_budget.query_count()),
                    );
                    // Remaining budget after this step, so `xazz run --json` / dashboards
                    // (issue #117) need not re-derive it from total − spent.
                    obj.insert(
                        "budget_remaining".into(),
                        serde_json::json!(dp_budget.remaining()),
                    );
                    obj.insert(
                        "budget_remaining_delta".into(),
                        serde_json::json!(dp_budget.remaining_delta()),
                    );
                }
                // Single-line self-contained marker (parse-safe even if broken by newlines/emoji).
                println!("[xazz:dp] {}", dp_json);
                eprintln!(
                    "[xazz] DP {}: {} (ε={}, δ={}, Δf={}, {}={:.4}) — {} {:?} | {} ε {:.2}/{:.2} · δ {:.2e}/{:.2e}",
                    tr("applied", "적용"),
                    report.mechanism,
                    report.epsilon,
                    report
                        .delta
                        .map(|d| format!("{d:.2e}"))
                        .unwrap_or_else(|| "0".to_string()),
                    report.sensitivity,
                    tr("noise parameter", "노이즈 파라미터"),
                    report.noise_param,
                    tr("columns", "컬럼"),
                    report.noised_columns,
                    tr("budget", "예산"),
                    dp_budget.spent(),
                    dp_budget.total(),
                    dp_budget.spent_delta(),
                    dp_budget.total_delta(),
                );

                lf = noised.lazy();
            }
            IrStep::Side(SideOp::Save { path, format }) => {
                let snapshot = lf.clone().collect()?;
                save_dataframe(&snapshot, path, *format)?;
                eprintln!(
                    "[xazz] save('{}') {}: {} {} × {}",
                    path,
                    tr("done", "완료"),
                    format.as_str(),
                    snapshot.height(),
                    snapshot.width()
                );
                lf = snapshot.lazy();
            }
        }
    }

    let df = collect_lazy(lf, source_is_large)?;
    Ok(Some(df))
}

// ── Burn deep-learning execution (v0.4) ───────────────────────────────────

/// ModelDecl handling — logs the model definition and registers layer info for training.
fn handle_model_decl(name: &str, layers: &[LayerKind]) {
    println!();
    println!("🧠 [xazz Model Declaration: {}]", name);
    println!("{}", "─".repeat(60));
    println!(
        "  {} ({}):",
        tr("layer configuration", "레이어 구성"),
        layers.len()
    );
    for (i, layer) in layers.iter().enumerate() {
        let layer_desc = match layer {
            LayerKind::Dense(n) => format!("Dense({})", n),
            LayerKind::ReLU => "ReLU()".to_string(),
            LayerKind::Sigmoid => "Sigmoid()".to_string(),
            LayerKind::Tanh => "Tanh()".to_string(),
            LayerKind::Softmax => "Softmax()".to_string(),
            LayerKind::Dropout(r) => format!("Dropout({})", r),
            LayerKind::BatchNorm => "BatchNorm()".to_string(),
            LayerKind::Conv1d {
                out_channels,
                kernel_size,
            } => format!("Conv1d({}, {})", out_channels, kernel_size),
            LayerKind::Embedding { vocab, embed_dim } => {
                format!("Embedding({}, {})", vocab.display(), embed_dim)
            }
        };
        println!("    [{}] {}  →  {}", i, layer_desc, layer.to_burn_str());
    }
    println!();

    // [xazz:model] JSON marker — emitted so the server/IDE can parse model info
    let model_json = serde_json::json!({
        "type": "model_decl",
        "name": name,
        "layers": layers.iter().map(|l| format!("{:?}", l)).collect::<Vec<_>>(),
        "burn_code": layers.iter().map(|l| l.to_burn_str()).collect::<Vec<_>>(),
    });
    println!(
        "[xazz:model] {}",
        serde_json::to_string(&model_json).unwrap_or_default()
    );
}

/// Split-preferred MAE/R² display cells for the sweep table (D3): the validation
/// value when a split is configured, else the training value. Non-finite values
/// (classification sweeps) render as `-`.
fn sweep_metric_cells(combo: &crate::dl::SweepCombo) -> (String, String) {
    let cell = |value: f64| {
        if value.is_finite() {
            format!("{value:.6}")
        } else {
            "-".to_string()
        }
    };
    (
        cell(combo.val_mae.unwrap_or(combo.train_mae)),
        cell(combo.val_r2.unwrap_or(combo.train_r2)),
    )
}

/// Prints a hyperparameter sweep table (D3) — one row per combination plus the winner.
fn print_sweep_report(report: &crate::dl::SweepReport) {
    println!("{}", "─".repeat(60));
    let scope = if report.combos.len() < report.total_combos {
        format!("{}/{}", report.combos.len(), report.total_combos)
    } else {
        report.combos.len().to_string()
    };
    let tiebreak = if report.tiebreak.is_empty() {
        String::new()
    } else {
        let axes = report
            .tiebreak
            .iter()
            .map(|t| t.id())
            .collect::<Vec<_>>()
            .join(",");
        format!(", {}: {}", tr("tiebreak", "동률 기준"), axes)
    };
    println!(
        "🔎  {} ({} {})  [{}: {}, {}: {}{}]",
        tr("hyperparameter sweep", "하이퍼파라미터 스윕"),
        scope,
        tr("combinations", "조합"),
        tr("metric", "지표"),
        report.metric.id(),
        tr("sort", "정렬"),
        report.sort.id(),
        tiebreak
    );
    println!(
        "  {:>3}  {:>6}  {:>7}  {:>10}  {:>12}  {:>12}  {:>12}  {:>10}  {:>10}",
        "#",
        tr("epochs", "에폭"),
        tr("batch", "배치"),
        tr("lr", "학습률"),
        tr("val loss", "검증 손실"),
        tr("train loss", "학습 손실"),
        "MAE",
        "R²",
        tr("metric", "지표")
    );
    for (i, c) in report.combos.iter().enumerate() {
        let val = c
            .final_val_loss
            .map(|v| format!("{v:.6}"))
            .unwrap_or_else(|| "-".to_string());
        let score = crate::dl::SweepReport::score(c, report.metric);
        let metric_value = if report.metric.lower_is_better() {
            score
        } else {
            -score
        };
        // Split-preferred MAE/R², matching the sweep `metric` column (D3).
        let (mae, r2) = sweep_metric_cells(c);
        let mark = if i == report.best_index { " ★" } else { "" };
        println!(
            "  {:>3}  {:>6}  {:>7}  {:>10.6}  {:>12}  {:>12.6}  {:>12}  {:>10}  {:>10.6}{}",
            i,
            c.epochs,
            c.batch_size,
            c.learning_rate,
            val,
            c.final_train_loss,
            mae,
            r2,
            metric_value,
            mark
        );
        if c.stopped_early {
            println!(
                "       └─ {} (best epoch {})",
                tr("stopped early", "조기 종료"),
                c.best_epoch
            );
        }
    }
    if let Some(best) = report.combos.get(report.best_index) {
        println!(
            "★  {}: #{} (epochs={}, batch={}, lr={:.6})",
            tr("best combination", "최적 조합"),
            report.best_index,
            best.epochs,
            best.batch_size,
            best.learning_rate
        );
        // Every combination trains on the same inputs, so the winner's counts
        // represent the whole grid (issue D3 follow-up).
        if best.embedding_out_of_range > 0 || best.embedding_non_integer > 0 {
            println!(
                "  {} : {} / {}",
                tr(
                    "embedding diagnostics (out-of-range / non-integer)",
                    "임베딩 진단(범위 밖/비정수)"
                ),
                best.embedding_out_of_range,
                best.embedding_non_integer
            );
        }
    }
    println!();
}

/// Prints the trained model's (TrainedModel) report to the console.
fn print_train_report(trained: &crate::dl::TrainedModel) {
    let report = &trained.report;
    println!("{}", "─".repeat(60));
    println!("✅  {}", tr("training complete", "학습 완료"));
    println!("  {}  : {}", tr("input dim", "입력 차원"), report.input_dim);
    println!(
        "  {}  : {}",
        tr("output dim", "출력 차원"),
        report.output_dim
    );
    println!(
        "  {} : {}",
        tr("parameters", "파라미터 수"),
        report.num_params
    );
    if let Some(metrics) = &report.classification {
        println!("  cross-entropy (train): {:.6}", report.final_train_loss);
        if let Some(loss) = report.final_val_loss {
            println!("  cross-entropy (val): {loss:.6}");
        }
        for (partition, metrics) in std::iter::once(("train", metrics)).chain(
            report
                .validation_classification
                .as_ref()
                .map(|m| ("val", m)),
        ) {
            println!(
                "  {partition}: accuracy={:.6}, precision={:.6}, recall={:.6}, F1={:.6}",
                metrics.accuracy, metrics.precision, metrics.recall, metrics.f1
            );
            if let Some(auc) = metrics.auc {
                println!("  AUC ({partition}): {auc:.6}");
            }
        }
    } else {
        println!(
            "  {} : {:.6}",
            tr("final loss (MSE)", "최종 손실(MSE)"),
            report.final_train_loss
        );
        if let Some(v) = report.final_val_loss {
            println!(
                "  {} : {:.6}",
                tr("validation loss (MSE)", "검증 손실(MSE)"),
                v
            );
        }
        println!(
            "  {} : {:.6}",
            tr("final MAE (train)", "최종 MAE(학습)"),
            report.final_train_mae
        );
        if let Some(v) = report.final_val_mae {
            println!("  {} : {:.6}", tr("MAE (val)", "MAE(검증)"), v);
        }
        println!(
            "  {} : {:.6}",
            tr("final R² (train)", "최종 R²(학습)"),
            report.final_train_r2
        );
        if let Some(v) = report.final_val_r2 {
            println!("  {} : {:.6}", tr("R² (val)", "R²(검증)"), v);
        }
    }
    if report.embedding_out_of_range > 0 {
        println!(
            "  {} : {}",
            tr("embedding out-of-range indices", "임베딩 범위 밖 인덱스"),
            report.embedding_out_of_range
        );
    }
    if report.embedding_non_integer > 0 {
        println!(
            "  {} : {}",
            tr("embedding non-integer inputs", "임베딩 비정수 입력"),
            report.embedding_non_integer
        );
    }
    println!(
        "  {}  : {:?}",
        tr("feature columns", "특성 컬럼"),
        report.feature_names
    );
    if !report.predictions.is_empty() {
        println!("  {}  :", tr("sample predictions", "샘플 예측"));
        for i in 0..report.predictions.len().min(5) {
            println!(
                "    [{i}] {} = {:.4}   {} = {:.4}",
                tr("predicted", "예측"),
                report.predictions[i],
                tr("actual", "실제"),
                report.targets[i]
            );
        }
    }
    println!(
        "  {} : {}",
        tr("checkpoint", "체크포인트"),
        report.checkpoint_path
    );
    println!();
}

/// Exports the policy report to stdout via the `[xazz:policy]` marker.
///
/// The server/IDE parses this marker to show the block reason and remediation hint.
/// It is always emitted regardless of block/pass, so the frontend can trust that
/// "the check ran".
fn emit_policy_marker(report: &xazz_compiler::PolicyReport) {
    match serde_json::to_string(report) {
        Ok(json) => println!("[xazz:policy] {}", json),
        Err(e) => eprintln!(
            "[xazz] ⚠️ {}: {}",
            tr(
                "policy report serialization failed",
                "정책 리포트 직렬화 실패"
            ),
            e
        ),
    }
}

// ── Streaming engine support tests (issue #53) ───────────────────────────

#[cfg(test)]
mod streaming_tests {
    use super::{
        StreamingMode, collect_lazy_with_mode, collect_selected,
        validate_polars_streaming_overrides,
    };
    use polars::prelude::{IntoLazy, df};

    #[test]
    fn streaming_mode_parsing_rejects_invalid_values() {
        assert_eq!(StreamingMode::parse(None).unwrap(), StreamingMode::Auto);
        for (value, expected) in [
            ("auto", StreamingMode::Auto),
            ("AUTO", StreamingMode::Auto),
            ("1", StreamingMode::On),
            ("true", StreamingMode::On),
            ("TRUE", StreamingMode::On),
            ("0", StreamingMode::Off),
            ("false", StreamingMode::Off),
            ("FALSE", StreamingMode::Off),
        ] {
            assert_eq!(StreamingMode::parse(Some(value)).unwrap(), expected);
        }
        for value in ["", "on", "off", "ture", " 1 ", "yes"] {
            let error = StreamingMode::parse(Some(value)).unwrap_err();
            assert!(error.to_string().contains("XAZZ_STREAMING"));
        }
    }

    #[test]
    fn polars_streaming_overrides_are_rejected() {
        use std::ffi::OsStr;

        let enabled = Some(OsStr::new("1"));
        for (auto, force, expected_name) in [
            (enabled, None, "POLARS_AUTO_NEW_STREAMING"),
            (None, enabled, "POLARS_FORCE_NEW_STREAMING"),
            (enabled, enabled, "POLARS_AUTO_NEW_STREAMING"),
        ] {
            let error = validate_polars_streaming_overrides(auto, force).unwrap_err();
            assert!(error.to_string().contains(expected_name));
        }
        for inactive in [None, Some(OsStr::new("0")), Some(OsStr::new("true"))] {
            validate_polars_streaming_overrides(inactive, inactive).unwrap();
        }
    }

    #[test]
    fn streaming_failure_does_not_retry_or_emit_success() {
        for (requested, source_is_large) in
            [(StreamingMode::On, false), (StreamingMode::Auto, true)]
        {
            let mut calls = Vec::new();
            let mut markers = Vec::new();
            let error = collect_selected(
                requested,
                source_is_large,
                |streaming| {
                    calls.push(streaming);
                    if streaming {
                        Err("original streaming failure")
                    } else {
                        // 메모리 수집은 성공하는 상황이어도 스트리밍 실패를 숨기면 안 된다.
                        Ok(())
                    }
                },
                |marker| markers.push(marker),
            )
            .unwrap_err();
            assert_eq!(error, "original streaming failure");
            assert_eq!(calls, [true]);
            assert!(markers.is_empty());
        }
    }

    #[test]
    fn polars_streaming_error_is_preserved_without_success_marker() {
        for requested in [StreamingMode::On, StreamingMode::Auto] {
            let lf = df!("v" => [1i64])
                .unwrap()
                .lazy()
                .select([polars::prelude::col("missing_column")]);
            let mut markers = Vec::new();
            let error = collect_lazy_with_mode(lf, true, requested, |marker| markers.push(marker))
                .unwrap_err();
            assert!(
                error
                    .downcast_ref::<polars::prelude::PolarsError>()
                    .is_some()
            );
            assert!(error.to_string().contains("missing_column"));
            assert!(markers.is_empty());
        }
    }

    // 작은 입력으로 수집 경로와 결과를 검증한다. 2억 행의 메모리 사용 증거는 아니다.
    #[test]
    fn streaming_engine_supports_benchmark_operators() {
        let frame = df!(
            "g" => ["a", "a", "b", "b", "c"],
            "v" => [1i64, 5, 10, 20, 40],
        )
        .unwrap();

        let lf = frame
            .clone()
            .lazy()
            .filter(polars::prelude::col("v").gt(0))
            .group_by([polars::prelude::col("g")])
            .agg([polars::prelude::col("v").sum().alias("s")])
            .sort(
                ["s"],
                polars::prelude::SortMultipleOptions::default().with_order_descending(true),
            )
            .limit(2);

        for (requested, source_is_large, engine) in [
            (StreamingMode::On, false, "streaming"),
            (StreamingMode::Off, true, "in-memory"),
            (StreamingMode::Auto, false, "in-memory"),
            (StreamingMode::Auto, true, "streaming"),
        ] {
            let mut markers = Vec::new();
            let out = collect_lazy_with_mode(lf.clone(), source_is_large, requested, |marker| {
                markers.push(marker)
            })
            .expect("선택한 수집 경로에서 벤치 연산이 성공해야 함");
            assert_eq!(out.height(), 2);
            let sums: Vec<_> = out
                .column("s")
                .unwrap()
                .i64()
                .unwrap()
                .into_no_null_iter()
                .collect();
            assert_eq!(sums, [40, 30]);
            assert_eq!(
                markers,
                [serde_json::json!({
                    "requested": requested.as_str(),
                    "engine": engine,
                    "status": "ok",
                })]
            );
        }
    }
}

// ── DuckDB source connector tests (issue #56, Track A3) ───────────────────

#[cfg(test)]
mod duckdb_tests {
    use super::*;

    #[test]
    fn parses_duckdb_uri() {
        let (db, sql) =
            parse_duckdb_uri("duckdb://:memory:?sql=SELECT 1 AS a").expect("should parse");
        assert_eq!(db, ":memory:");
        assert_eq!(sql, "SELECT 1 AS a");

        let (db, sql) =
            parse_duckdb_uri("duckdb://data.db?sql=SELECT * FROM t").expect("should parse");
        assert_eq!(db, "data.db");
        assert_eq!(sql, "SELECT * FROM t");
    }

    #[test]
    fn non_duckdb_path_is_not_a_uri() {
        assert!(parse_duckdb_uri("data.csv").is_none());
        assert!(parse_duckdb_uri("duckdb://noproto").is_none());
    }

    #[test]
    // 3.14 / 2.71 are arbitrary DuckDB sample values, not the math constants.
    #[allow(clippy::approx_constant)]
    fn loads_query_result_as_df() {
        let df = load_duckdb_as_df(
            "duckdb://:memory:?sql=SELECT 1 AS id, 'alpha' AS label, 3.14 AS val UNION ALL SELECT 2, 'beta', 2.71",
        )
        .expect("duckdb query should run");
        assert_eq!(df.height(), 2);
        assert_eq!(df.width(), 3);
        // id is i64
        let id_vals: Vec<i64> = df
            .column("id")
            .unwrap()
            .as_materialized_series()
            .i64()
            .unwrap()
            .iter()
            .flatten()
            .collect();
        assert_eq!(id_vals, vec![1, 2]);
        // label is str
        let label_vals: Vec<&str> = df
            .column("label")
            .unwrap()
            .as_materialized_series()
            .str()
            .unwrap()
            .iter()
            .flatten()
            .collect();
        assert_eq!(label_vals, vec!["alpha", "beta"]);
        // val is f64 (Decimal coerced)
        let val_vals: Vec<f64> = df
            .column("val")
            .unwrap()
            .as_materialized_series()
            .f64()
            .unwrap()
            .iter()
            .flatten()
            .collect();
        assert!((val_vals[0] - 3.14).abs() < 1e-9, "val[0]={}", val_vals[0]);
        assert!((val_vals[1] - 2.71).abs() < 1e-9, "val[1]={}", val_vals[1]);
    }

    #[test]
    fn empty_result_is_empty_df() {
        let df = load_duckdb_as_df("duckdb://:memory:?sql=SELECT 1 AS a WHERE 1=0")
            .expect("empty query should run");
        assert_eq!(df.height(), 0);
    }
}

// ── PostgreSQL source connector tests (issue #54, Track A3) ───────────────

#[cfg(test)]
mod postgres_tests {
    use super::*;

    #[test]
    fn parses_postgres_uri() {
        let (conn, sql) =
            parse_postgres_uri("postgres://user:pass@localhost:5432/mydb?sql=SELECT 1 AS a")
                .expect("should parse");
        assert_eq!(conn, "postgres://user:pass@localhost:5432/mydb");
        assert_eq!(sql, "SELECT 1 AS a");

        // Other query parameters survive (only ?sql= is consumed).
        let (conn, _sql) =
            parse_postgres_uri("postgres://user@host/db?sslmode=disable&sql=SELECT 2")
                .expect("should parse");
        assert_eq!(conn, "postgres://user@host/db?sslmode=disable");
    }

    #[test]
    fn non_postgres_path_is_not_a_uri() {
        assert!(parse_postgres_uri("data.csv").is_none());
        assert!(parse_postgres_uri("duckdb://x?sql=SELECT 1").is_none());
        // No ?sql= → not loadable.
        assert!(parse_postgres_uri("postgres://user@host/db").is_none());
    }

    #[test]
    fn postgres_without_server_errors_gracefully() {
        // No local Postgres in CI/dev by default — connecting to a closed port
        // must return a clear Err, never panic/segfault.
        let err = load_postgres_as_df("postgres://user:pass@127.0.0.1:1/x?sql=SELECT 1");
        assert!(err.is_err(), "should fail to connect on port 1");
        let msg = err.unwrap_err().to_string();
        assert!(
            msg.contains("PostgreSQL") || msg.contains("postgres"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn parses_pg_text_by_declared_type() {
        use postgres::types::Type;
        // INT4 (bare integer literal) and NUMERIC (bare decimal literal) are the
        // exact types a direct typed read silently dropped to NULL.
        assert!(matches!(
            pg_parse_text(&Type::INT4, "9700000"),
            PgCell::Int(9700000)
        ));
        assert!(matches!(pg_parse_text(&Type::INT8, "42"), PgCell::Int(42)));
        assert!(matches!(pg_parse_text(&Type::INT2, "7"), PgCell::Int(7)));
        assert!(matches!(
            pg_parse_text(&Type::FLOAT8, "45.5"),
            PgCell::Float(f) if (f - 45.5).abs() < 1e-9
        ));
        assert!(matches!(
            pg_parse_text(&Type::NUMERIC, "45.5"),
            PgCell::Float(f) if (f - 45.5).abs() < 1e-9
        ));
        assert!(matches!(
            pg_parse_text(&Type::TEXT, "seoul"),
            PgCell::Str(s) if s == "seoul"
        ));
        assert!(matches!(
            pg_parse_text(&Type::BOOL, "t"),
            PgCell::Str(s) if s == "true"
        ));
        // Non-numeric text for a numeric type is preserved, never dropped.
        assert!(matches!(
            pg_parse_text(&Type::NUMERIC, "not-a-number"),
            PgCell::Str(_)
        ));
    }

    #[test]
    fn quotes_pg_identifiers() {
        assert_eq!(pg_quote_ident("region"), "\"region\"");
        assert_eq!(pg_quote_ident("weird\"name"), "\"weird\"\"name\"");
    }
}

// ── Small-source load cache tests (bench double-scan regression) ──────────

#[cfg(test)]
mod load_cache_tests {
    use super::*;

    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn tmp_csv(tag: &str) -> std::path::PathBuf {
        let n = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "xazz_load_cache_{tag}_{}_{n}.csv",
            std::process::id()
        ));
        std::fs::write(&path, "a,b\n1,2\n3,4\n").expect("write temp csv");
        path
    }

    #[test]
    fn repeated_small_load_reuses_first_read() {
        let path = tmp_csv("reuse");
        let p = path.to_str().unwrap().to_string();
        let mut cache = HashMap::new();
        let opts = LoadOptions::default();

        let first = load_small_source_cached(&mut cache, &p, &opts).expect("first load");
        assert_eq!(first.height(), 2);
        assert_eq!(cache.len(), 1);

        // Remove the source between calls: a re-read would fail, so success proves
        // the second load came from the cache (one scan for repeated `load()`).
        std::fs::remove_file(&path).expect("remove temp csv");
        let second = load_small_source_cached(&mut cache, &p, &opts).expect("cached load");
        assert_eq!(second.height(), 2);
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn distinct_parse_options_are_cached_separately() {
        let path = tmp_csv("opts");
        let p = path.to_str().unwrap().to_string();
        let mut cache = HashMap::new();

        load_small_source_cached(&mut cache, &p, &LoadOptions::default()).expect("default load");
        let custom = LoadOptions {
            separator: Some(b';'),
            has_header: Some(false),
        };
        // Distinct options → distinct key → cache miss (the file still exists here).
        load_small_source_cached(&mut cache, &p, &custom).expect("custom load");
        assert_eq!(cache.len(), 2);
    }
}

#[cfg(test)]
mod sweep_report_tests {
    use super::sweep_metric_cells;
    use crate::dl::SweepCombo;

    fn combo(
        train_mae: f64,
        val_mae: Option<f64>,
        train_r2: f64,
        val_r2: Option<f64>,
    ) -> SweepCombo {
        SweepCombo {
            epochs: 1,
            batch_size: 1,
            learning_rate: 0.01,
            final_train_loss: 0.0,
            final_val_loss: None,
            stopped_early: false,
            best_epoch: 0,
            train_mae,
            val_mae,
            train_r2,
            val_r2,
            embedding_out_of_range: 0,
            embedding_non_integer: 0,
            classification: None,
            validation_classification: None,
            selected: false,
        }
    }

    /// The table cells prefer the validation split when present, else training.
    #[test]
    fn sweep_metric_cells_prefer_validation_split() {
        let with_split = combo(1.5, Some(2.5), 0.4, Some(0.6));
        assert_eq!(
            sweep_metric_cells(&with_split),
            ("2.500000".into(), "0.600000".into())
        );

        let no_split = combo(1.5, None, 0.4, None);
        assert_eq!(
            sweep_metric_cells(&no_split),
            ("1.500000".into(), "0.400000".into())
        );
    }

    /// Classification sweeps carry no regression metrics, rendered as `-`.
    #[test]
    fn sweep_metric_cells_render_non_finite_as_dash() {
        let classification = combo(f64::NAN, None, f64::NAN, None);
        assert_eq!(
            sweep_metric_cells(&classification),
            ("-".into(), "-".into())
        );
    }
}
