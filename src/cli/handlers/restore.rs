//! `restore` 서브커맨드 핸들러 — config 로드 → 복구 파이프라인 실행 → 요약 출력.
//!
//! 풀 복구 + 시점 복구(PITR, `--at`). 복구 대상은 `--target`(URI 직접)·`--target-profile`(다른
//! 프로파일의 source)·미지정 시 프로파일 자신 source(in-place) 순으로 정한다([`resolve_restore_target`]).
//! 그 외 `--id`/최신 자동 선택·`--only`(선택적)·`--force`/대화형 가드·`--dry-run`·`--skip-precheck`를
//! 지원하고 로컬/S3 destination을 모두 다룬다. PITR은 MongoDB(oplog 재생)·PostgreSQL(logical decoding
//! 재생) 양쪽을 지원한다([`handle_pitr`] → Mongo는 [`run_pitr`], PG는 [`handle_pg_pitr`]).

use std::io::IsTerminal;
use std::path::PathBuf;

use crate::cli::args::RestoreArgs;
use crate::cli::output::{
    field_line, field_line_toned, status_token, style, style_stderr, OutputFlags, OutputMode, Tone,
};
use crate::cli::progress::{new_counter, ProgressKind, ProgressReporter};
use crate::config::env::collect_overrides_from_process;
use crate::config::file::{DestinationConfig, Profile};
use crate::config::merged::MergeInput;
use crate::config::secret::Secret;
use crate::config::ResolvedConfig;
use crate::engine::compare::{compare_with_target, CompareEngine, CompareReport};
use crate::error::{Result, XBackupError};
use crate::i18n::Lang;
use crate::manifest::schema::BackupType;
use crate::manifest::store::ManifestStore;
use crate::pipeline::mysql_pitr::{run_mysql_pitr, MysqlPitrPlan, MysqlPitrRequest};
use crate::pipeline::pg_pitr::{run_pg_pitr, PgPitrPlan, PgPitrRequest};
use crate::pipeline::pitr::{run_pitr, PitrPlan, PitrRequest};
use crate::pipeline::restore::{
    export_to_dir, run_restore, RestoreOutcome, RestorePlan, RestoreRequest,
};
use crate::storage::{from_config, Storage};

/// `restore --json` 출력 스키마 버전.
///
/// 필드 의미가 바뀌면 올린다 — 소비자(웹 콘솔)가 버전으로 파서를 고르고, 모르는 버전을
/// 만나면 조용히 오파싱하는 대신 명확히 실패할 수 있게 하기 위함이다.
///
/// 풀 복구와 PITR(Mongo/PG/MySQL), 계획과 완료 요약까지 여덟 가지 모양이 이 한 버전을
/// 공유한다 — 소비자가 보는 명령이 `restore` 하나이므로, 모양은 `dry_run`·`database` 같은
/// 필드로 구분하고 버전은 명령 단위로 올린다.
const RESTORE_JSON_SCHEMA: u32 = 1;

/// `restore` 핸들러 진입점.
pub async fn handle(
    config_path: Option<PathBuf>,
    lang_flag: Option<crate::i18n::Lang>,
    args: RestoreArgs,
) -> Result<()> {
    // lock 충돌·config 부재/읽기 실패로 activate 전에 끝날 수 있는 경로들도 --lang을
    // 따르도록 미리 잡아 둔다(§tr_lang! 주석 참고). config가 읽히면 아래(또는 handle_pitr
    // 안)에서 다시 정한다.
    crate::i18n::set_active(lang_flag.unwrap_or_default());

    // 동시 실행 잠금(FR-12) — 같은 프로파일의 backup/restore/prune과 직렬화한다.
    // PITR·풀 복구 양쪽을 덮도록 --at 분기보다 먼저 잡고, 가드(_lock)를 끝까지 유지한다.
    let _lock = crate::lock::acquire(&args.profile)?;

    // PITR(--at) 분기 — base 풀 복원 + 증분 슬라이스 재생으로 시점 복구(Mongo oplog / PG
    // logical decoding). 대상 DB 종류는 handle_pitr 안에서 분기한다.
    if let Some(at) = args.at.clone() {
        return handle_pitr(config_path, lang_flag, args, at).await;
    }

    // 1) config 로드 + 레이어 병합(file + ENV).
    let config_toml = match &config_path {
        Some(path) => Some(std::fs::read_to_string(path).map_err(|e| {
            XBackupError::Config(crate::tr_lang!(
                lang_flag.unwrap_or_default(),
                "failed to read the config file ({}): {e}",
                "config 파일 읽기 실패({}): {e}",
                path.display()
            ))
        })?),
        None => None,
    };
    let lang = crate::i18n::activate_from_toml(lang_flag, config_toml.as_deref());
    let overrides = collect_overrides_from_process();
    let resolved = ResolvedConfig::build(MergeInput {
        config_toml: config_toml.as_deref(),
        profile_name: &args.profile,
        overrides: &overrides,
    })?;

    // --to-dir: DB 서버로 복원하는 대신 백업을 로컬 mongodump 덤프로 추출한다(서버 불필요).
    //   target 해석·연결을 전부 건너뛰는 별도 경로.
    if let Some(to_dir) = args.to_dir.clone() {
        return handle_export(&resolved, &args, to_dir, lang).await;
    }

    // 2) 복구 대상 URI·출처: --target(URI) > --target-profile(다른 프로파일 source) >
    //    프로파일 자신 source(in-place 기본).
    let (target_uri, target_origin) =
        resolve_restore_target(&args, config_toml.as_deref(), &overrides, &resolved)?;

    // 3) destination 구성 — local/s3 모두 from_config로. 멀티 destination이면 --from으로
    //    특정 복제본을 고를 수 있고(미지정 시 primary), 모든 복제본은 동일 바이트라 어디서
    //    읽어도 같다.
    let storage = select_restore_storage(
        &resolved.profile,
        &resolved.profile_name,
        args.from.as_deref(),
    )?;

    // 출력 모드 결정(R15) — CLI > config(mode.output) > stderr TTY 자동.
    let mode = OutputMode::resolve_from_env(
        OutputFlags {
            json: args.json,
            quiet: args.quiet,
            progress: args.progress,
        },
        Some(resolved.profile.mode.output.as_str()),
    );

    // 실행 컨텍스트를 **백업 선택(피커) 전에** 먼저 보여준다 — "어떤 프로파일·어느 store의
    // 백업을, 어디로 복구하는지"가 고를 때부터 보이도록(다중 DB·다중 프로파일 오조작 방지).
    crate::cli::output::print_run_context(
        &args.profile,
        Some(crate::engine::DbKind::from_uri(target_uri.expose())),
        mode,
    );
    // 백업을 읽어올 store 위치(list의 `store:`와 동일 의미) — 선택 대상이 어느 저장소인지 명시.
    let store_dest = resolved.profile.select_destination(args.from.as_deref())?;
    let store_label = store_location_label(&store_dest);
    crate::cli::output::print_backup_store(&store_label, mode);
    // 복구가 어느 host로 들어가는지 명시(자격증명 마스킹) — in-place 기본값이라 운영 DB
    // 오버라이트 사고를 막는다. 대상 출처(--target / --target-profile / 프로파일 source)도 함께 보인다.
    crate::cli::output::print_restore_target(&target_uri, &target_origin, mode, lang);

    // TTY 여부 — 대화형 선택/확인 가능 여부. stdin/stderr 모두 터미널일 때만 인터랙션한다
    //   (선택·확인 입력은 stdin, 표시는 stderr; stdout은 결과 전용).
    // Bubble Tea는 대체 화면을 stdout에 그린다. 세 표준 스트림이 모두 TTY일 때만 열어
    // stdout 파이프의 기계 출력 계약을 지킨다.
    let is_tty = std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && std::io::stderr().is_terminal();

    // 복구할 백업 결정: --id 있으면 그대로, 없고 대화형(TTY·비-json·비-quiet)이면 fuzzy
    //   피커로 고르게 한다(최신이 기본). 비대화형/기계출력은 최신 풀백업 자동선택으로 폴백.
    let backup_id = resolve_backup_id(&args, storage.as_ref(), is_tty, lang).await?;

    // 진행 표시(R16): mongorestore stdin으로 흘리는 바이트를 폴링한다. 복원 입력 총량은
    //   압축 백업이면 복호화·압축해제 후 크기라 사전에 정확히 모르므로 부정형(spinner)으로
    //   처리 바이트·속도를 stderr에 표시한다(dry-run이면 표시 불필요 — 무변경 계획만).
    let progress_counter = new_counter();

    // 4) 복구 요청 조립(진행 카운터 주입 — dry-run이 아니면 폴링한다).
    let request = RestoreRequest {
        target_uri,
        mongorestore_program: "mongorestore".to_string(),
        backup_id,
        only: args.only.clone(),
        force: args.force,
        dry_run: args.dry_run,
        skip_precheck: args.skip_precheck,
        timeout_secs: resolved.profile.source.connect_timeout_secs,
        progress_counter: if args.dry_run {
            None
        } else {
            Some(std::sync::Arc::clone(&progress_counter))
        },
    };

    let reporter = if request.dry_run {
        ProgressReporter::disabled(progress_counter)
    } else {
        ProgressReporter::start(
            mode,
            ProgressKind::Indeterminate {
                label: "복구".into(),
            },
            progress_counter,
        )
    };
    // 덮어쓰기 확인 프롬프트는 스피너가 도는 stderr에 그려지므로, 바를 잠시 비운 채
    // 출력·입력을 받도록 suspend로 감싼다(안 그러면 [y/N] 줄이 스피너 프레임에 덮인다).
    let suspend = reporter.suspend_handle();
    let result = run_restore(&request, storage.as_ref(), is_tty, |plan| {
        suspend.run(|| prompt_confirm(plan, lang))
    })
    .await;
    reporter.finish().await;
    let outcome = result?;

    // 4.5) 복구 직후 행 수 확인 — 드라이런과 `--no-verify-rows`는 건너뛴다. 복구는 이미 끝났으므로
    //      확인이 실패하거나 어긋나도 복구를 되돌리지 않고 경고(exit 4)로만 알린다.
    let row_check = if request.dry_run || args.no_verify_rows {
        RowCheck::Skipped
    } else {
        row_check_after_restore(
            storage.as_ref(),
            &outcome,
            &request.target_uri,
            mode.shows_human_summary(),
            lang,
        )
        .await
    };

    // 5) 출력. dry-run은 계획을, 실제 복구는 완료 요약을 낸다. 진행=stderr, 결과=stdout.
    //    복구 대상(host)은 자격증명을 가린 형태로 계획/요약/json 모두에 명시한다.
    let destination = crate::cli::output::redact_uri(request.target_uri.expose());
    if request.dry_run {
        print_plan(&outcome.plan, mode.emits_json(), &destination, lang);
    } else if mode.emits_json() {
        let mut summary = build_restore_summary_json(&outcome, &destination);
        attach_row_check(&mut summary, &row_check);
        println!("{summary}");
    } else if mode.shows_human_summary() {
        const W: usize = 15;
        println!(
            "{}",
            style(lang.sel("Restore complete", "복구 완료"), Tone::Success)
        );
        println!(
            "{}",
            field_line_toned("id", &outcome.backup_id, W, Tone::Value)
        );
        println!(
            "{}",
            field_line_toned("destination", &destination, W, Tone::Value)
        );
        println!(
            "{}",
            field_line(
                "stored size",
                format!(
                    "{} bytes",
                    style(&outcome.stored_size_bytes.to_string(), Tone::Value)
                ),
                W,
            )
        );
        if let Some(only) = &outcome.plan.ns_include {
            println!("{}", field_line_toned("target ns", only, W, Tone::Value));
        }
        print_row_check(&row_check, W, lang);
    }

    row_check.into_result()
}

/// 복구 직후 행 수 확인의 결과.
#[derive(Debug)]
enum RowCheck {
    /// 확인하지 않았다(드라이런, `--no-verify-rows`, 행 수가 기록되지 않은 백업 등).
    Skipped,
    Done(CompareReport),
    /// 확인 자체가 실패했다(접속·조회 오류). 복구는 끝난 상태다.
    Failed(String),
}

impl RowCheck {
    /// 어긋남이나 확인 실패는 경고(exit 4)로 마감한다. 복구는 이미 끝났다.
    fn into_result(self) -> Result<()> {
        match self {
            Self::Skipped => Ok(()),
            Self::Done(report) if report.is_match() => Ok(()),
            Self::Done(report) => Err(XBackupError::VerifyWarning(crate::tr!(
                "the restore finished but row counts differ from the backup in {} entries",
                "복구는 끝났지만 백업과 행 수가 다른 항목이 {}개 있습니다",
                report.mismatched().count()
            ))),
            Self::Failed(reason) => Err(XBackupError::VerifyWarning(crate::tr!(
                "the restore finished but the row count check failed: {reason}",
                "복구는 끝났지만 행 수 확인에 실패했습니다: {reason}"
            ))),
        }
    }
}

/// 복구한 백업의 manifest에 기록된 행 수와 대상 DB의 행 수를 대조한다.
///
/// 대상에 원래 있던 다른 테이블은 복구가 지우지 않으므로 `EXTRA`는 보고하지 않는다. `--only`로
/// 일부만 복구했으면 그 항목만 비교한다. 행 수가 없거나 지원하지 않는 백업이면 건너뛴다.
async fn row_check_after_restore(
    storage: &dyn Storage,
    outcome: &RestoreOutcome,
    target: &Secret,
    announce: bool,
    lang: Lang,
) -> RowCheck {
    let manifest = match ManifestStore::new(storage).read(&outcome.backup_id).await {
        Ok(manifest) => manifest,
        Err(e) => return RowCheck::Failed(e.to_string()),
    };
    let Some(mut counts) = manifest.table_rows.clone() else {
        return RowCheck::Skipped;
    };
    let engine =
        CompareEngine::from_archive_format(manifest.tool_versions.archive_format.as_deref());
    let Some(engine) = engine.filter(|e| {
        matches!(manifest.backup_type, BackupType::Full)
            && e.matches_target(crate::engine::DbKind::from_uri(target.expose()))
    }) else {
        return RowCheck::Skipped;
    };
    if let Some(only) = &outcome.plan.ns_include {
        counts.retain(|name, _| name == only);
    }
    if counts.is_empty() {
        return RowCheck::Skipped;
    }

    if announce {
        eprintln!(
            "{}",
            style_stderr(
                lang.sel("checking row counts…", "행 수 확인 중…"),
                Tone::Muted
            )
        );
    }
    match compare_with_target(engine, target, counts, &[], false, false, None).await {
        Ok(report) => RowCheck::Done(report),
        Err(e) => RowCheck::Failed(e.to_string()),
    }
}

/// 복구 요약에 행 수 확인 결과를 덧붙인다(사람용).
fn print_row_check(check: &RowCheck, width: usize, lang: Lang) {
    match check {
        RowCheck::Skipped => {}
        RowCheck::Done(report) => {
            let total = report.tables.len();
            let rows: u64 = report.tables.iter().filter_map(|t| t.backup_rows).sum();
            let differing = report.mismatched().count();
            if differing == 0 {
                println!(
                    "{}",
                    field_line_toned(
                        "row check",
                        lang.sel(
                            &format!("{total} entries match ({rows} rows)"),
                            &format!("{total}개 항목 일치 ({rows}행)"),
                        ),
                        width,
                        Tone::Success,
                    )
                );
            } else {
                println!(
                    "{}",
                    field_line_toned(
                        "row check",
                        lang.sel(
                            &format!("{differing} of {total} entries differ"),
                            &format!("{total}개 중 {differing}개 항목 불일치"),
                        ),
                        width,
                        Tone::Danger,
                    )
                );
                for t in report.mismatched() {
                    let show = |rows: Option<u64>| rows.map_or("-".to_string(), |n| n.to_string());
                    println!(
                        "    {} {}: backup {} / target {}",
                        status_token(t.status.label(), Tone::Danger),
                        t.table,
                        show(t.backup_rows),
                        show(t.target_rows)
                    );
                }
            }
        }
        RowCheck::Failed(reason) => {
            println!(
                "{}",
                field_line_toned(
                    "row check",
                    lang.sel("not completed (see warning)", "완료하지 못함(경고 참고)"),
                    width,
                    Tone::Warning,
                )
            );
            tracing::debug!(%reason, "복구 후 행 수 확인 실패");
        }
    }
}

/// 복구 요약 JSON에 `row_check`를 더한다. 확인하지 않았으면 키를 넣지 않는다.
fn attach_row_check(summary: &mut serde_json::Value, check: &RowCheck) {
    match check {
        RowCheck::Skipped => {}
        RowCheck::Done(report) => {
            summary["row_check"] = serde_json::json!({
                "match": report.is_match(),
                "compared": report.tables.len(),
                "mismatched": report.mismatched().map(|t| serde_json::json!({
                    "table": t.table,
                    "backup_rows": t.backup_rows,
                    "target_rows": t.target_rows,
                    "status": t.status.label().to_ascii_lowercase(),
                })).collect::<Vec<_>>(),
            });
        }
        RowCheck::Failed(reason) => {
            summary["row_check"] = serde_json::json!({ "error": reason });
        }
    }
}

/// `--to-dir` 경로 — 백업을 **서버 없이** 로컬 mongodump 덤프 디렉터리로 추출한다.
///
/// target 해석·연결을 전혀 하지 않는다. 백업 선택(`--id`/피커/최신)·`--from`·`--only`·dry-run·
/// `--json`은 일반 복구와 동일하게 동작하고, 실제 쓰기는 [`export_to_dir`]가 한다(native 풀
/// 백업만 — 가드는 거기서). 끝에 `mongorestore <DIR>` 안내를 덧붙인다.
async fn handle_export(
    resolved: &ResolvedConfig,
    args: &RestoreArgs,
    to_dir: PathBuf,
    lang: Lang,
) -> Result<()> {
    let storage = select_restore_storage(
        &resolved.profile,
        &resolved.profile_name,
        args.from.as_deref(),
    )?;
    let mode = OutputMode::resolve_from_env(
        OutputFlags {
            json: args.json,
            quiet: args.quiet,
            progress: args.progress,
        },
        Some(resolved.profile.mode.output.as_str()),
    );
    crate::cli::output::print_run_context(&args.profile, None, mode);

    let is_tty = std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && std::io::stderr().is_terminal();
    let backup_id = resolve_backup_id(args, storage.as_ref(), is_tty, lang).await?;

    // dry-run: 무엇을 어디로 추출할지만 알리고 무변경(피커는 위에서 이미 선택값 반영).
    if args.dry_run {
        let target = backup_id.as_deref().unwrap_or("(latest full)");
        if mode.emits_json() {
            println!(
                "{}",
                serde_json::json!({
                    "dry_run": true,
                    "backup_id": backup_id,
                    "to_dir": to_dir.display().to_string(),
                })
            );
        } else {
            const W: usize = 12;
            println!(
                "{}",
                style(
                    lang.sel(
                        "Export plan (dry-run) — no files written",
                        "추출 계획(dry-run) — 파일 미생성"
                    ),
                    Tone::Plan,
                )
            );
            println!("{}", field_line_toned("backup", target, W, Tone::Value));
            println!(
                "{}",
                field_line_toned("to-dir", to_dir.display().to_string(), W, Tone::Value)
            );
        }
        return Ok(());
    }

    // 출력 디렉터리에 기존 내용이 있으면 경고(같은 이름 파일은 덮어쓴다).
    if !mode.emits_json() && crate::engine::native::export::dir_nonempty(&to_dir) {
        eprintln!(
            "{}",
            style_stderr(
                lang.sel(
                    &format!(
                        "⚠ output dir is not empty — same-named files will be overwritten: {}",
                        to_dir.display()
                    ),
                    &format!(
                        "⚠ 출력 디렉터리가 비어있지 않습니다 — 같은 이름 파일은 덮어씁니다: {}",
                        to_dir.display()
                    ),
                ),
                Tone::Warning,
            )
        );
    }

    let outcome = export_to_dir(
        storage.as_ref(),
        backup_id.as_deref(),
        &to_dir,
        args.only.as_deref(),
    )
    .await?;

    if mode.emits_json() {
        println!(
            "{}",
            serde_json::json!({
                "backup_id": outcome.backup_id,
                "to_dir": outcome.out_dir.display().to_string(),
                "collections": outcome.summary.collections,
                "documents": outcome.summary.documents,
                "bytes": outcome.summary.bytes,
                "exported": true,
            })
        );
    } else if mode.shows_human_summary() {
        const W: usize = 14;
        println!(
            "{}",
            style(lang.sel("Export complete", "추출 완료"), Tone::Success)
        );
        println!(
            "{}",
            field_line_toned("backup id", &outcome.backup_id, W, Tone::Value)
        );
        println!(
            "{}",
            field_line_toned(
                "to-dir",
                outcome.out_dir.display().to_string(),
                W,
                Tone::Value
            )
        );
        println!(
            "{}",
            field_line_toned(
                "collections",
                outcome.summary.collections.to_string(),
                W,
                Tone::Value
            )
        );
        println!(
            "{}",
            field_line_toned(
                "documents",
                outcome.summary.documents.to_string(),
                W,
                Tone::Value
            )
        );
        println!(
            "{}",
            field_line(
                "size",
                crate::engine::mongo::status::human_bytes(outcome.summary.bytes as i64),
                W,
            )
        );
        println!(
            "{}",
            style(
                lang.sel(
                    &format!(
                        "→ restore with:  mongorestore {}",
                        outcome.out_dir.display()
                    ),
                    &format!("→ 복원:  mongorestore {}", outcome.out_dir.display())
                ),
                Tone::Plan,
            )
        );
    }
    Ok(())
}

/// 복구할 백업 ID를 정한다 — `--id` 우선, 없고 대화형이면 fuzzy 피커, 그 외는 `None`(최신 자동).
///
/// - `--id` 지정: 그대로 사용한다.
/// - 비대화형(비-TTY)·기계출력(`--json`)·조용(`--quiet`): 인터랙션 없이 `None`을 돌려준다
///   — `build_plan`이 최신 풀백업을 자동 선택한다(기존 동작 보존, cron/CI 안전).
/// - 대화형: 풀+완료 후보를 fuzzy 피커로 고르게 한다(최신이 기본). 후보가 없으면 `None`으로
///   폴백해 `latest_full_manifest`가 명확한 에러를 내게 하고, 사용자가 취소(Esc)하면 거부(exit 1).
async fn resolve_backup_id(
    args: &RestoreArgs,
    storage: &dyn Storage,
    is_tty: bool,
    lang: Lang,
) -> Result<Option<String>> {
    if let Some(id) = &args.id {
        return Ok(Some(id.clone()));
    }
    if !is_tty || args.json || args.quiet {
        return Ok(None);
    }
    let choices = crate::cli::picker::full_backup_choices(storage).await?;
    if choices.is_empty() {
        return Ok(None);
    }
    match crate::cli::picker::pick_backup(&choices, lang).await? {
        Some(id) => Ok(Some(id)),
        None => Err(XBackupError::Failure(crate::tr!(
            "cancelled the backup selection",
            "백업 선택을 취소했습니다"
        ))),
    }
}

/// 풀 복구 dry-run 계획 JSON 값을 만든다(순수 — 출력 부작용 없음).
fn build_plan_json(plan: &RestorePlan, destination: &str) -> serde_json::Value {
    serde_json::json!({
        "schema": RESTORE_JSON_SCHEMA,
        "dry_run": true,
        "backup_id": plan.backup_id,
        "backup_type": format!("{:?}", plan.backup_type),
        "destination": destination,
        "source_server_version": plan.source_server_version,
        "target_server_version": plan.target_server_version,
        "stored_size_bytes": plan.stored_size_bytes,
        "ns_include": plan.ns_include,
        "conflicting_namespaces": plan.conflicting_namespaces,
        "version_warning": plan.version_warning,
    })
}

/// 풀 복구 완료 요약 JSON 값을 만든다(순수 — 출력 부작용 없음).
fn build_restore_summary_json(outcome: &RestoreOutcome, destination: &str) -> serde_json::Value {
    serde_json::json!({
        "schema": RESTORE_JSON_SCHEMA,
        "backup_id": outcome.backup_id,
        "stored_size_bytes": outcome.stored_size_bytes,
        "destination": destination,
        "restored": true,
    })
}

/// dry-run 계획을 출력한다(체인·대상·예상 크기·충돌 — PRD §FR-3). 시크릿은 출력하지 않는다.
/// `destination`은 [`redact_uri`](crate::cli::output::redact_uri)로 가린 복구 대상 host다.
fn print_plan(plan: &RestorePlan, json: bool, destination: &str, lang: Lang) {
    if json {
        println!("{}", build_plan_json(plan, destination));
        return;
    }

    const W: usize = 22;
    println!(
        "{}",
        style(
            lang.sel(
                "Restore plan (dry-run) — no changes applied",
                "복구 계획(dry-run) — 실제 변경 없음"
            ),
            Tone::Plan,
        )
    );
    println!(
        "{}",
        field_line_toned("destination", destination, W, Tone::Value)
    );
    println!(
        "{}",
        field_line_toned("backup id", &plan.backup_id, W, Tone::Value)
    );
    println!(
        "{}",
        field_line_toned("type", format!("{:?}", plan.backup_type), W, Tone::Value)
    );
    println!(
        "{}",
        field_line_toned("source server", &plan.source_server_version, W, Tone::Value)
    );
    if let Some(v) = &plan.target_server_version {
        println!("{}", field_line_toned("target server", v, W, Tone::Value));
    }
    println!(
        "{}",
        field_line(
            "est. stored size",
            format!(
                "{} bytes",
                style(&plan.stored_size_bytes.to_string(), Tone::Value)
            ),
            W,
        )
    );
    match &plan.ns_include {
        Some(ns) => println!(
            "{}",
            field_line(
                "target ns",
                format!(
                    "{}{}",
                    style(ns, Tone::Value),
                    lang.sel(" (selective restore)", "(선택적 복구)")
                ),
                W,
            )
        ),
        None => println!(
            "{}",
            field_line_toned("target ns", lang.sel("all", "전체"), W, Tone::Value)
        ),
    }
    if plan.conflicting_namespaces.is_empty() {
        println!(
            "{}",
            field_line_toned(
                "conflicting ns",
                lang.sel("none (empty target)", "없음(빈 대상)"),
                W,
                Tone::Success,
            )
        );
    } else {
        println!(
            "{}",
            field_line(
                "conflicting ns",
                format!(
                    "{} — {}",
                    style(
                        &plan.conflicting_namespaces.len().to_string(),
                        Tone::Warning
                    ),
                    plan.conflicting_namespaces.join(", ")
                ),
                W,
            )
        );
        println!(
            "{}",
            field_line_toned(
                "note",
                lang.sel(
                    "target already has data — an actual restore needs --force or interactive confirmation",
                    "기존 데이터가 있습니다 — 실제 복구는 --force 또는 대화형 확인 필요"
                ),
                W,
                Tone::Warning,
            )
        );
    }
    if let Some(w) = &plan.version_warning {
        println!("{}", field_line_toned("warning", w, W, Tone::Warning));
    }
}

/// 대화형 확인 프롬프트(TTY). 기존 데이터 덮어쓰기 전 명시적 동의를 받는다.
fn prompt_confirm(plan: &RestorePlan, lang: Lang) -> bool {
    use std::io::Write;
    eprintln!(
        "{}",
        style_stderr(
            &format!(
                "{}{} namespaces): {}",
                lang.sel(
                    "warning: target already has data (",
                    "경고: 복원 대상에 기존 데이터가 있습니다("
                ),
                plan.conflicting_namespaces.len(),
                plan.conflicting_namespaces.join(", ")
            ),
            Tone::Warning,
        ),
    );
    eprint!(
        "{} ",
        style_stderr(
            &format!(
                "{} [y/N]",
                lang.sel(
                    "Overwrite this data and proceed with the restore?",
                    "이 데이터를 덮어쓰고 복구를 진행하시겠습니까?"
                )
            ),
            Tone::Warning,
        )
    );
    let _ = std::io::stderr().flush();

    let mut input = String::new();
    if std::io::stdin().read_line(&mut input).is_err() {
        return false;
    }
    matches!(input.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

// ── PITR(--at) 분기 (t9) ──────────────────────────────────────────────────

/// PITR 복구 핸들러 — `--at` 분기. base 풀 복원 후 증분 슬라이스를 목표 시점까지 재생한다.
/// 대상이 PostgreSQL이면 [`handle_pg_pitr`](logical decoding 재생)로 위임하고, 그 외(Mongo)는
/// oplog 재생([`run_pitr`])을 수행한다.
///
/// 절차: PITR+--only 즉시 거부(exit 2) → config·URI·storage 해석 → (PG면 위임) → [`run_pitr`] →
/// 결정 종료 ts({t,i}+wall-clock)·체인 보고 출력.
async fn handle_pitr(
    config_path: Option<PathBuf>,
    lang_flag: Option<crate::i18n::Lang>,
    args: RestoreArgs,
    at: String,
) -> Result<()> {
    // PITR + --only 병용 즉시 거부(pitfall 1-4: --oplogReplay는 ns 필터와 병용 불가, PRD Edge Case).
    crate::pipeline::pitr::reject_pitr_with_only(args.only.as_deref())?;

    // 출력 언어 해석(설명 텍스트 ko/en) — config_path의 [output].language를 본다.
    let config_toml = match &config_path {
        Some(path) => std::fs::read_to_string(path).ok(),
        None => None,
    };
    let lang = crate::i18n::activate_from_toml(lang_flag, config_toml.as_deref());

    // config·URI·storage·타임아웃·대상 출처 해석(풀 복구 경로와 동일 규칙).
    let (target_uri, storage, timeout_secs, target_origin) =
        resolve_target_and_storage(&config_path, &args)?;

    // 파일 대상은 시점 복구 개념이 없다(변경 스트림 부재) — 명확히 거부(P2-1).
    if crate::engine::DbKind::from_uri(target_uri.expose()) == crate::engine::DbKind::File {
        return Err(XBackupError::Usage(
            "PITR(--at)은 파일 백업을 지원하지 않습니다 — 파일 백업은 풀 스냅샷 복구만 \
             가능합니다(restore --id <백업ID>)"
                .into(),
        ));
    }
    // PostgreSQL 대상은 logical decoding 기반 PITR로 분기한다(base 풀 복원 + 증분 DML 재생).
    if crate::engine::DbKind::from_uri(target_uri.expose()) == crate::engine::DbKind::Postgres {
        return handle_pg_pitr(
            target_uri,
            storage,
            timeout_secs,
            target_origin,
            args,
            at,
            lang,
        )
        .await;
    }
    // MySQL 대상은 binlog 기반 PITR로 분기한다(base 풀 복원 + 증분 ROW 재생).
    if crate::engine::DbKind::from_uri(target_uri.expose()) == crate::engine::DbKind::Mysql {
        return handle_mysql_pitr(
            target_uri,
            storage,
            timeout_secs,
            target_origin,
            args,
            at,
            lang,
        )
        .await;
    }

    // 여기까지 왔으면 Mongo PITR. 실행 컨텍스트 + 복구 대상(host) 표시.
    let mode = crate::cli::output::context_mode(args.json);
    crate::cli::output::print_run_context(&args.profile, Some(crate::engine::DbKind::Mongo), mode);
    crate::cli::output::print_restore_target(&target_uri, &target_origin, mode, lang);
    let destination = crate::cli::output::redact_uri(target_uri.expose());

    let request = PitrRequest {
        target_uri,
        mongorestore_program: "mongorestore".to_string(),
        at,
        force: args.force,
        dry_run: args.dry_run,
        skip_precheck: args.skip_precheck,
        timeout_secs,
    };

    let is_tty = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let outcome = run_pitr(&request, storage.as_ref(), is_tty, |plan| {
        prompt_confirm(plan, lang)
    })
    .await?;

    if request.dry_run {
        print_pitr_plan(&outcome.plan, args.json, &destination, lang);
    } else if args.json {
        println!("{}", build_pitr_summary_json(&outcome, &destination));
    } else if !args.quiet {
        const W: usize = 20;
        println!(
            "{}",
            style(
                lang.sel("PITR restore complete", "PITR 복구 완료"),
                Tone::Success
            )
        );
        println!(
            "{}",
            field_line_toned("destination", &destination, W, Tone::Value)
        );
        println!(
            "{}",
            field_line_toned("base id", &outcome.plan.base_id, W, Tone::Value)
        );
        println!(
            "{}",
            field_line_toned(
                "replayed slices",
                outcome.replayed_slices.to_string(),
                W,
                Tone::Value,
            )
        );
        println!(
            "{}",
            field_line_toned(
                "decided end ts",
                format!(
                    "{{t:{}, i:{}}}  ({})",
                    outcome.plan.decided_ts.t,
                    outcome.plan.decided_ts.i,
                    outcome.plan.decided_wall_clock
                ),
                W,
                Tone::Value,
            )
        );
    }

    Ok(())
}

/// PostgreSQL 시점 복구 핸들러 — base 풀 복원 + 증분 슬라이스 재생(`--at <RFC3339>|latest`).
///
/// `--id`로 base 풀백업을 고정할 수 있다(미지정 시 최신 PG 풀백업). `--only`(선택적 복구)는
/// PG PITR에서 미지원이라 거부한다.
async fn handle_pg_pitr(
    target_uri: Secret,
    storage: Box<dyn Storage>,
    timeout_secs: Option<u64>,
    target_origin: crate::cli::output::RestoreTargetOrigin,
    args: RestoreArgs,
    at: String,
    lang: Lang,
) -> Result<()> {
    if args.only.is_some() {
        return Err(XBackupError::Usage(crate::tr!("PostgreSQL point-in-time restore (--at) cannot be combined with --only (selective restore)", "PG 시점 복구(--at)는 --only(선택적 복구)와 함께 쓸 수 없습니다")));
    }

    let mode = crate::cli::output::context_mode(args.json);
    crate::cli::output::print_run_context(
        &args.profile,
        Some(crate::engine::DbKind::Postgres),
        mode,
    );
    crate::cli::output::print_restore_target(&target_uri, &target_origin, mode, lang);
    let destination = crate::cli::output::redact_uri(target_uri.expose());

    let request = PgPitrRequest {
        target_uri,
        at,
        base_id: args.id.clone(),
        force: args.force,
        dry_run: args.dry_run,
        timeout_secs,
    };

    let is_tty = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let outcome = run_pg_pitr(&request, storage.as_ref(), is_tty, |conflicts| {
        prompt_confirm_pg(conflicts, lang)
    })
    .await?;

    if request.dry_run {
        print_pg_pitr_plan(&outcome.plan, args.json, &destination, lang);
    } else if args.json {
        println!("{}", build_pg_pitr_summary_json(&outcome, &destination));
    } else if !args.quiet {
        const W: usize = 20;
        println!(
            "{}",
            style(
                lang.sel(
                    "PITR restore complete (PostgreSQL)",
                    "PITR 복구 완료(PostgreSQL)"
                ),
                Tone::Success,
            )
        );
        println!(
            "{}",
            field_line_toned("destination", &destination, W, Tone::Value)
        );
        println!(
            "{}",
            field_line_toned("base id", &outcome.plan.base_id, W, Tone::Value)
        );
        println!(
            "{}",
            field_line_toned(
                "replayed slices",
                outcome.replayed_slices.to_string(),
                W,
                Tone::Value,
            )
        );
        println!(
            "{}",
            field_line_toned(
                "applied changes",
                outcome.applied_changes.to_string(),
                W,
                Tone::Value,
            )
        );
        println!(
            "{}",
            field_line_toned("target", &outcome.plan.target_label, W, Tone::Value)
        );
    }

    Ok(())
}

/// MySQL 시점 복구 핸들러 — base 풀 복원 + 증분 ROW 슬라이스 재생(`--at <RFC3339>|latest`).
async fn handle_mysql_pitr(
    target_uri: Secret,
    storage: Box<dyn Storage>,
    timeout_secs: Option<u64>,
    target_origin: crate::cli::output::RestoreTargetOrigin,
    args: RestoreArgs,
    at: String,
    lang: Lang,
) -> Result<()> {
    if args.only.is_some() {
        return Err(XBackupError::Usage(crate::tr!(
            "MySQL point-in-time restore (--at) cannot be combined with --only (selective restore)",
            "MySQL 시점 복구(--at)는 --only(선택적 복구)와 함께 쓸 수 없습니다"
        )));
    }

    let mode = crate::cli::output::context_mode(args.json);
    crate::cli::output::print_run_context(&args.profile, Some(crate::engine::DbKind::Mysql), mode);
    crate::cli::output::print_restore_target(&target_uri, &target_origin, mode, lang);
    let destination = crate::cli::output::redact_uri(target_uri.expose());

    let request = MysqlPitrRequest {
        target_uri,
        at,
        base_id: args.id.clone(),
        force: args.force,
        dry_run: args.dry_run,
        timeout_secs,
    };

    let is_tty = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let outcome = run_mysql_pitr(&request, storage.as_ref(), is_tty, |conflicts| {
        prompt_confirm_pg(conflicts, lang)
    })
    .await?;

    if request.dry_run {
        print_mysql_pitr_plan(&outcome.plan, args.json, &destination, lang);
    } else if args.json {
        println!("{}", build_mysql_pitr_summary_json(&outcome, &destination));
    } else if !args.quiet {
        const W: usize = 20;
        println!(
            "{}",
            style(
                lang.sel("PITR restore complete (MySQL)", "PITR 복구 완료(MySQL)"),
                Tone::Success,
            )
        );
        println!(
            "{}",
            field_line_toned("destination", &destination, W, Tone::Value)
        );
        println!(
            "{}",
            field_line_toned("base id", &outcome.plan.base_id, W, Tone::Value)
        );
        println!(
            "{}",
            field_line_toned(
                "replayed slices",
                outcome.replayed_slices.to_string(),
                W,
                Tone::Value,
            )
        );
        println!(
            "{}",
            field_line_toned(
                "applied changes",
                outcome.applied_changes.to_string(),
                W,
                Tone::Value,
            )
        );
        println!(
            "{}",
            field_line_toned("target", &outcome.plan.target_label, W, Tone::Value)
        );
    }

    Ok(())
}

/// MySQL PITR dry-run 계획 JSON 값을 만든다(순수 — 출력 부작용 없음).
fn build_mysql_pitr_plan_json(plan: &MysqlPitrPlan, destination: &str) -> serde_json::Value {
    serde_json::json!({
        "schema": RESTORE_JSON_SCHEMA,
        "dry_run": true,
        "base_id": plan.base_id,
        "destination": destination,
        "incremental_ids": plan.incremental_ids,
        "target": plan.target_label,
        "conflicting_tables": plan.conflicting_tables,
        "database": "mysql",
    })
}

/// MySQL PITR 완료 요약 JSON 값을 만든다(순수 — 출력 부작용 없음).
fn build_mysql_pitr_summary_json(
    outcome: &crate::pipeline::mysql_pitr::MysqlPitrOutcome,
    destination: &str,
) -> serde_json::Value {
    serde_json::json!({
        "schema": RESTORE_JSON_SCHEMA,
        "base_id": outcome.plan.base_id,
        "incremental_ids": outcome.plan.incremental_ids,
        "target": outcome.plan.target_label,
        "destination": destination,
        "replayed_slices": outcome.replayed_slices,
        "applied_changes": outcome.applied_changes,
        "database": "mysql",
        "restored": true,
    })
}

/// MySQL PITR dry-run 계획을 출력한다(PG와 동일 형식).
fn print_mysql_pitr_plan(plan: &MysqlPitrPlan, json: bool, destination: &str, lang: Lang) {
    if json {
        println!("{}", build_mysql_pitr_plan_json(plan, destination));
        return;
    }
    const W: usize = 22;
    println!(
        "{}",
        style(
            lang.sel(
                "PITR restore plan (dry-run, MySQL) — no changes applied",
                "PITR 복구 계획(dry-run, MySQL) — 실제 변경 없음"
            ),
            Tone::Plan,
        )
    );
    println!(
        "{}",
        field_line_toned("destination", destination, W, Tone::Value)
    );
    println!(
        "{}",
        field_line_toned("base id", &plan.base_id, W, Tone::Value)
    );
    if plan.incremental_ids.is_empty() {
        println!(
            "{}",
            field_line_toned(
                "incremental chain",
                lang.sel("none (base only)", "없음(base만 복원)"),
                W,
                Tone::Muted,
            )
        );
    } else {
        println!(
            "{}",
            field_line(
                "incremental chain",
                format!(
                    "{} — {}",
                    style(&plan.incremental_ids.len().to_string(), Tone::Value),
                    plan.incremental_ids.join(", ")
                ),
                W,
            )
        );
    }
    println!(
        "{}",
        field_line_toned("target", &plan.target_label, W, Tone::Value)
    );
    if plan.conflicting_tables.is_empty() {
        println!(
            "{}",
            field_line_toned(
                "conflicting tables",
                lang.sel("none (empty target)", "없음(빈 대상)"),
                W,
                Tone::Success,
            )
        );
    } else {
        println!(
            "{}",
            field_line(
                "conflicting tables",
                format!(
                    "{} — {}",
                    style(&plan.conflicting_tables.len().to_string(), Tone::Warning),
                    preview_list(&plan.conflicting_tables)
                ),
                W,
            )
        );
    }
}

/// 목록을 최대 5개까지 미리보기로 잘라 표시한다(나머지는 "+N more").
fn preview_list(list: &[String]) -> String {
    const MAX: usize = 5;
    if list.len() <= MAX {
        list.join(", ")
    } else {
        format!("{}, +{} more", list[..MAX].join(", "), list.len() - MAX)
    }
}

/// PG PITR 대화형 확인 — 충돌 테이블 목록을 보이고 덮어쓰기 동의를 받는다.
fn prompt_confirm_pg(conflicts: &[String], lang: Lang) -> bool {
    use std::io::Write;
    eprintln!(
        "{}",
        style_stderr(
            &format!(
                "{}{} tables): {}",
                lang.sel(
                    "warning: target already has data (",
                    "경고: 복원 대상에 기존 데이터가 있습니다("
                ),
                conflicts.len(),
                preview_list(conflicts)
            ),
            Tone::Warning,
        ),
    );
    eprint!(
        "{} ",
        style_stderr(
            &format!(
                "{} [y/N]",
                lang.sel(
                    "Overwrite this data and proceed with the PITR restore?",
                    "이 데이터를 덮어쓰고 PITR 복구를 진행하시겠습니까?"
                )
            ),
            Tone::Warning,
        )
    );
    let _ = std::io::stderr().flush();
    let mut input = String::new();
    if std::io::stdin().read_line(&mut input).is_err() {
        return false;
    }
    matches!(input.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// PG PITR dry-run 계획 JSON 값을 만든다(순수 — 출력 부작용 없음).
fn build_pg_pitr_plan_json(plan: &PgPitrPlan, destination: &str) -> serde_json::Value {
    serde_json::json!({
        "schema": RESTORE_JSON_SCHEMA,
        "dry_run": true,
        "base_id": plan.base_id,
        "destination": destination,
        "incremental_ids": plan.incremental_ids,
        "target": plan.target_label,
        "conflicting_tables": plan.conflicting_tables,
        "database": "postgresql",
    })
}

/// PG PITR 완료 요약 JSON 값을 만든다(순수 — 출력 부작용 없음).
fn build_pg_pitr_summary_json(
    outcome: &crate::pipeline::pg_pitr::PgPitrOutcome,
    destination: &str,
) -> serde_json::Value {
    serde_json::json!({
        "schema": RESTORE_JSON_SCHEMA,
        "base_id": outcome.plan.base_id,
        "incremental_ids": outcome.plan.incremental_ids,
        "target": outcome.plan.target_label,
        "destination": destination,
        "replayed_slices": outcome.replayed_slices,
        "applied_changes": outcome.applied_changes,
        "database": "postgresql",
        "restored": true,
    })
}

/// PG PITR dry-run 계획 출력. 시크릿 미출력.
/// `destination`은 [`redact_uri`](crate::cli::output::redact_uri)로 가린 복구 대상 host다.
fn print_pg_pitr_plan(plan: &PgPitrPlan, json: bool, destination: &str, lang: Lang) {
    if json {
        println!("{}", build_pg_pitr_plan_json(plan, destination));
        return;
    }
    const W: usize = 22;
    println!(
        "{}",
        style(
            lang.sel(
                "PITR restore plan (dry-run, PostgreSQL) — no changes applied",
                "PITR 복구 계획(dry-run, PostgreSQL) — 실제 변경 없음"
            ),
            Tone::Plan,
        )
    );
    println!(
        "{}",
        field_line_toned("destination", destination, W, Tone::Value)
    );
    println!(
        "{}",
        field_line_toned("base id", &plan.base_id, W, Tone::Value)
    );
    if plan.incremental_ids.is_empty() {
        println!(
            "{}",
            field_line_toned(
                "incremental chain",
                lang.sel("none (base only)", "없음(base만 복원)"),
                W,
                Tone::Muted,
            )
        );
    } else {
        println!(
            "{}",
            field_line(
                "incremental chain",
                format!(
                    "{} — {}",
                    style(&plan.incremental_ids.len().to_string(), Tone::Value),
                    plan.incremental_ids.join(", ")
                ),
                W,
            )
        );
    }
    println!(
        "{}",
        field_line_toned("target", &plan.target_label, W, Tone::Value)
    );
    if plan.conflicting_tables.is_empty() {
        println!(
            "{}",
            field_line_toned(
                "conflicting tables",
                lang.sel("none (empty target)", "없음(빈 대상)"),
                W,
                Tone::Success,
            )
        );
    } else {
        println!(
            "{}",
            field_line(
                "conflicting tables",
                format!(
                    "{} — {}",
                    style(&plan.conflicting_tables.len().to_string(), Tone::Warning),
                    preview_list(&plan.conflicting_tables)
                ),
                W,
            )
        );
        println!(
            "{}",
            field_line_toned(
                "note",
                lang.sel(
                    "target already has data — an actual restore needs --force or interactive confirmation",
                    "기존 데이터가 있습니다 — 실제 복구는 --force 또는 대화형 확인 필요"
                ),
                W,
                Tone::Warning,
            )
        );
    }
}

/// 복구 대상 URI와 그 출처를 정한다 — 우선순위: `--target`(URI 직접) > `--target-profile`(같은
/// config의 다른 프로파일 source) > 프로파일 자신 source(in-place 기본). clap이 두 플래그를 택일로
/// 막으므로 (Some, Some)에는 도달하지 않지만, URI 우선으로 안전하게 처리한다. `--target-profile`은
/// migrate와 동일 규칙 — 대상 프로파일을 별도 해석해 그 source 접속을 복구 대상으로 쓴다.
fn resolve_restore_target(
    args: &RestoreArgs,
    config_toml: Option<&str>,
    overrides: &[(String, String)],
    resolved: &ResolvedConfig,
) -> Result<(Secret, crate::cli::output::RestoreTargetOrigin)> {
    use crate::cli::output::RestoreTargetOrigin;
    match (&args.target, &args.target_profile) {
        (Some(uri), _) => Ok((Secret::new(uri.clone()), RestoreTargetOrigin::Flag)),
        (None, Some(tp)) => {
            let tcfg = ResolvedConfig::build(MergeInput {
                config_toml,
                profile_name: tp,
                overrides,
            })?;
            let uri = tcfg.resolved_uri.ok_or_else(|| {
                XBackupError::Config(crate::tr!(
                    "target profile '{tp}' has no source.uri/uri_env",
                    "target 프로파일 '{tp}'에 source.uri/uri_env가 없습니다"
                ))
            })?;
            Ok((uri, RestoreTargetOrigin::Profile(tp.clone())))
        }
        (None, None) => {
            let uri = resolved.resolved_uri.clone().ok_or_else(|| {
                XBackupError::Config(crate::tr!("profile '{}' has no source.uri/uri_env, and neither --target nor --target-profile was given", "프로파일 '{}'에 source.uri/uri_env가 없고 --target/--target-profile도 \
                     지정되지 않았습니다", resolved.profile_name))
            })?;
            Ok((uri, RestoreTargetOrigin::InPlace))
        }
    }
}

/// config 로드 → 복구 대상 URI·출처·local storage를 해석한다(풀/ PITR 공통 setup).
///
/// 풀 복구 경로의 1~3단계와 동일 규칙: [`resolve_restore_target`]로 대상을 정하고
/// destination을 [`select_restore_storage`]로 고른다. 시크릿은 [`Secret`]로 감싼다.
#[allow(clippy::type_complexity)]
fn resolve_target_and_storage(
    config_path: &Option<PathBuf>,
    args: &RestoreArgs,
) -> Result<(
    Secret,
    Box<dyn Storage>,
    Option<u64>,
    crate::cli::output::RestoreTargetOrigin,
)> {
    let config_toml = match config_path {
        Some(path) => Some(std::fs::read_to_string(path).map_err(|e| {
            XBackupError::Config(crate::tr!(
                "failed to read the config file ({}): {e}",
                "config 파일 읽기 실패({}): {e}",
                path.display()
            ))
        })?),
        None => None,
    };
    let overrides = collect_overrides_from_process();
    let resolved = ResolvedConfig::build(MergeInput {
        config_toml: config_toml.as_deref(),
        profile_name: &args.profile,
        overrides: &overrides,
    })?;

    let (target_uri, origin) =
        resolve_restore_target(args, config_toml.as_deref(), &overrides, &resolved)?;

    let storage = select_restore_storage(
        &resolved.profile,
        &resolved.profile_name,
        args.from.as_deref(),
    )?;
    Ok((
        target_uri,
        storage,
        resolved.profile.source.connect_timeout_secs,
        origin,
    ))
}

/// 복구에 쓸 destination 백엔드를 고른다 — 멀티 destination 중 `--from`(이름 또는
/// `type#idx`)으로 특정 복제본을, 미지정 시 primary(첫 destination)를 [`from_config`]로
/// 구성한다. 모든 복제본은 동일 바이트이므로 어디서 읽어도 결과가 같다.
///
/// dest(store)가 없는 **endpoint 전용** 프로파일(복구/이관 *대상*용)을 `--profile`로 넘기면,
/// 범용 "destination.type이 필요합니다" 대신 의도를 짚어주는 에러를 낸다 — 흔한 혼동이
/// "이 서버로 복구"인데, 그건 `--profile <백업프로파일> --target-profile <이 프로파일>`이다.
fn select_restore_storage(
    profile: &Profile,
    profile_name: &str,
    from: Option<&str>,
) -> Result<Box<dyn Storage>> {
    let dest = profile.select_destination(from)?;
    if dest.r#type.is_none() {
        return Err(XBackupError::Usage(crate::tr!("profile '{profile_name}' has no backup store (dest), so it cannot be a restore source (it is endpoint-only — for a restore/migration target). To restore onto this server, name the profile that has backups as the source and this profile as the target:
 x-backup restore --profile <backup-profile> --target-profile {profile_name}", "프로파일 '{profile_name}'은(는) 백업 store(dest)가 없어 복구 소스가 될 수 없습니다\
             (endpoint 전용 — 복구/이관 대상용). 이 서버로 복구하려면 백업을 가진 프로파일을 \
             소스로, 이 프로파일을 대상으로 지정하세요:\n  \
             x-backup restore --profile <백업프로파일> --target-profile {profile_name}")));
    }
    from_config(&dest)
}

/// destination의 사람용 위치 라벨(local 경로 / s3 버킷) — `list`의 `store:` 표기와 일관.
fn store_location_label(dest: &DestinationConfig) -> String {
    match dest.r#type.as_deref() {
        Some("local") => dest
            .path
            .clone()
            .unwrap_or_else(|| "local(경로 미설정)".to_string()),
        Some("s3") => dest
            .s3
            .as_ref()
            .and_then(|s| s.bucket.clone())
            .map(|b| format!("s3://{b}"))
            .unwrap_or_else(|| "s3".to_string()),
        _ => "(미설정)".to_string(),
    }
}

/// Mongo PITR dry-run 계획 JSON 값을 만든다(순수 — 출력 부작용 없음).
fn build_pitr_plan_json(plan: &PitrPlan, destination: &str) -> serde_json::Value {
    serde_json::json!({
        "schema": RESTORE_JSON_SCHEMA,
        "dry_run": true,
        "base_id": plan.base_id,
        "destination": destination,
        "incremental_ids": plan.incremental_ids,
        "target_unix": plan.target_unix,
        "decided_ts": { "t": plan.decided_ts.t, "i": plan.decided_ts.i },
        "decided_wall_clock": plan.decided_wall_clock,
        "limit_slice_id": plan.limit_slice_id,
        "estimated_bytes": plan.estimated_bytes,
    })
}

/// Mongo PITR 완료 요약 JSON 값을 만든다(순수 — 출력 부작용 없음).
fn build_pitr_summary_json(
    outcome: &crate::pipeline::pitr::PitrOutcome,
    destination: &str,
) -> serde_json::Value {
    serde_json::json!({
        "schema": RESTORE_JSON_SCHEMA,
        "base_id": outcome.plan.base_id,
        "incremental_ids": outcome.plan.incremental_ids,
        "decided_ts": { "t": outcome.plan.decided_ts.t, "i": outcome.plan.decided_ts.i },
        "decided_wall_clock": outcome.plan.decided_wall_clock,
        "replayed_slices": outcome.replayed_slices,
        "destination": destination,
        "restored": true,
    })
}

/// PITR dry-run 계획을 출력한다(base·증분 체인·결정 종료 ts·예상 크기 — 무변경). 시크릿 미출력.
/// `destination`은 [`redact_uri`](crate::cli::output::redact_uri)로 가린 복구 대상 host다.
fn print_pitr_plan(plan: &PitrPlan, json: bool, destination: &str, lang: Lang) {
    if json {
        println!("{}", build_pitr_plan_json(plan, destination));
        return;
    }

    const W: usize = 21;
    println!(
        "{}",
        style(
            lang.sel(
                "PITR restore plan (dry-run) — no changes applied",
                "PITR 복구 계획(dry-run) — 실제 변경 없음"
            ),
            Tone::Plan,
        )
    );
    println!(
        "{}",
        field_line_toned("destination", destination, W, Tone::Value)
    );
    println!(
        "{}",
        field_line_toned("base id", &plan.base_id, W, Tone::Value)
    );
    if plan.incremental_ids.is_empty() {
        println!(
            "{}",
            field_line_toned(
                "incremental chain",
                lang.sel(
                    "none (base reaches the target time)",
                    "없음(base만으로 목표 시점 도달)"
                ),
                W,
                Tone::Muted,
            )
        );
    } else {
        println!(
            "{}",
            field_line(
                "incremental chain",
                format!(
                    "{} — {}",
                    style(&plan.incremental_ids.len().to_string(), Tone::Value),
                    plan.incremental_ids.join(", ")
                ),
                W,
            )
        );
    }
    if let Some(limit) = &plan.limit_slice_id {
        println!(
            "{}",
            field_line(
                "limit slice",
                format!(
                    "{}{}",
                    style(limit, Tone::Value),
                    lang.sel(
                        " (--oplogLimit applied to this slice)",
                        "(이 슬라이스에 --oplogLimit 적용)"
                    )
                ),
                W,
            )
        );
    } else {
        println!(
            "{}",
            field_line_toned(
                "limit slice",
                lang.sel("none (replay the whole chain)", "없음(체인 전체 재생)"),
                W,
                Tone::Muted,
            )
        );
    }
    println!(
        "{}",
        field_line_toned(
            "decided end ts",
            format!(
                "{{t:{}, i:{}}}  ({})",
                plan.decided_ts.t, plan.decided_ts.i, plan.decided_wall_clock
            ),
            W,
            Tone::Value,
        )
    );
    println!(
        "{}",
        field_line(
            "est. stored size",
            format!(
                "{} bytes",
                style(&plan.estimated_bytes.to_string(), Tone::Value)
            ),
            W,
        )
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::schema::{BackupType, OplogTimestamp};
    use crate::pipeline::mysql_pitr::MysqlPitrOutcome;
    use crate::pipeline::pg_pitr::PgPitrOutcome;
    use crate::pipeline::pitr::{PitrOutcome, PitrPlan};

    const DEST: &str = "mongodb://***@127.0.0.1:27017";

    fn restore_plan() -> RestorePlan {
        RestorePlan {
            backup_id: "bk".into(),
            backup_type: BackupType::Full,
            source_server_version: "7.0.35".into(),
            stored_size_bytes: 42,
            ns_include: None,
            conflicting_namespaces: Vec::new(),
            target_server_version: Some("7.0.35".into()),
            version_warning: None,
        }
    }

    fn pitr_plan() -> PitrPlan {
        PitrPlan {
            base_id: "base".into(),
            incremental_ids: vec!["i1".into()],
            target_unix: 1_780_000_000,
            decided_ts: OplogTimestamp::new(100, 1),
            decided_wall_clock: "2026-06-12T00:00:00Z".into(),
            limit_slice_id: Some("i1".into()),
            estimated_bytes: 42,
        }
    }

    fn pg_pitr_plan() -> PgPitrPlan {
        PgPitrPlan {
            base_id: "base".into(),
            incremental_ids: vec!["i1".into()],
            max_commit_micros: None,
            target_label: "latest".into(),
            conflicting_tables: Vec::new(),
        }
    }

    fn mysql_pitr_plan() -> MysqlPitrPlan {
        MysqlPitrPlan {
            base_id: "base".into(),
            incremental_ids: vec!["i1".into()],
            max_commit_micros: None,
            target_label: "latest".into(),
            conflicting_tables: Vec::new(),
        }
    }

    /// stdout에 통째로 나가는 여덟 문서 전부가 최상위에 스키마 버전을 단다.
    ///
    /// `restore`는 풀/PITR × Mongo/PG/MySQL × 계획/요약으로 출력 모양이 여러 개라, 한 곳만
    /// 빠뜨려도 소비자는 그 경로에서만 조용히 버전을 잃는다. 여덟을 한 테스트로 묶어 둔다.
    #[test]
    fn every_top_level_document_carries_schema() {
        let docs = vec![
            ("풀 계획", build_plan_json(&restore_plan(), DEST)),
            (
                "풀 요약",
                build_restore_summary_json(
                    &RestoreOutcome {
                        backup_id: "bk".into(),
                        stored_size_bytes: 42,
                        plan: restore_plan(),
                    },
                    DEST,
                ),
            ),
            ("Mongo PITR 계획", build_pitr_plan_json(&pitr_plan(), DEST)),
            (
                "Mongo PITR 요약",
                build_pitr_summary_json(
                    &PitrOutcome {
                        plan: pitr_plan(),
                        replayed_slices: 1,
                    },
                    DEST,
                ),
            ),
            (
                "PG PITR 계획",
                build_pg_pitr_plan_json(&pg_pitr_plan(), DEST),
            ),
            (
                "PG PITR 요약",
                build_pg_pitr_summary_json(
                    &PgPitrOutcome {
                        plan: pg_pitr_plan(),
                        applied_changes: 3,
                        replayed_slices: 1,
                    },
                    DEST,
                ),
            ),
            (
                "MySQL PITR 계획",
                build_mysql_pitr_plan_json(&mysql_pitr_plan(), DEST),
            ),
            (
                "MySQL PITR 요약",
                build_mysql_pitr_summary_json(
                    &MysqlPitrOutcome {
                        plan: mysql_pitr_plan(),
                        applied_changes: 3,
                        replayed_slices: 1,
                    },
                    DEST,
                ),
            ),
        ];
        assert_eq!(docs.len(), 8, "출력 모양이 늘면 여기도 함께 늘어야 한다");
        for (what, v) in &docs {
            assert_eq!(
                v["schema"], RESTORE_JSON_SCHEMA,
                "{what}에 스키마 버전 누락"
            );
            assert_eq!(v["destination"], DEST, "{what}의 복구 대상 표기 누락");
        }
    }

    fn report(differs: bool) -> CompareReport {
        let backup = std::collections::BTreeMap::from([("t".to_string(), 3u64)]);
        let target =
            std::collections::BTreeMap::from([("t".to_string(), if differs { 2u64 } else { 3 })]);
        crate::engine::compare::compare_counts(&backup, &target, &Default::default())
    }

    /// 어긋남이나 확인 실패는 경고(exit 4)로 마감하고, 일치하거나 건너뛰면 성공이다.
    #[test]
    fn row_check_maps_to_warning_exit_only_when_something_is_off() {
        assert!(RowCheck::Skipped.into_result().is_ok());
        assert!(RowCheck::Done(report(false)).into_result().is_ok());

        let mismatch = RowCheck::Done(report(true)).into_result().unwrap_err();
        assert_eq!(mismatch.exit_code(), 4, "{mismatch}");
        let failed = RowCheck::Failed("boom".into()).into_result().unwrap_err();
        assert_eq!(failed.exit_code(), 4, "{failed}");
        assert!(failed.to_string().contains("boom"));
    }

    /// 확인하지 않았으면 `row_check` 키를 넣지 않고, 했으면 일치 여부와 어긋난 항목만 담는다.
    #[test]
    fn row_check_json_key_is_absent_when_skipped_and_lists_only_mismatches() {
        let base = serde_json::json!({ "restored": true });

        let mut skipped = base.clone();
        attach_row_check(&mut skipped, &RowCheck::Skipped);
        assert!(skipped.get("row_check").is_none());

        let mut matched = base.clone();
        attach_row_check(&mut matched, &RowCheck::Done(report(false)));
        assert_eq!(matched["row_check"]["match"], true);
        assert_eq!(matched["row_check"]["compared"], 1);
        assert_eq!(matched["row_check"]["mismatched"], serde_json::json!([]));

        let mut differing = base.clone();
        attach_row_check(&mut differing, &RowCheck::Done(report(true)));
        assert_eq!(differing["row_check"]["match"], false);
        assert_eq!(differing["row_check"]["mismatched"][0]["table"], "t");
        assert_eq!(
            differing["row_check"]["mismatched"][0]["status"],
            "mismatch"
        );

        let mut failed = base;
        attach_row_check(&mut failed, &RowCheck::Failed("x".into()));
        assert_eq!(failed["row_check"]["error"], "x");
    }

    /// 계획과 요약은 `dry_run`/`restored`로 갈린다 — 소비자가 둘을 헷갈리면 안 된다.
    #[test]
    fn plan_and_summary_are_distinguishable() {
        let plan = build_plan_json(&restore_plan(), DEST);
        assert_eq!(plan["dry_run"], true);
        assert!(plan.get("restored").is_none());

        let summary = build_restore_summary_json(
            &RestoreOutcome {
                backup_id: "bk".into(),
                stored_size_bytes: 42,
                plan: restore_plan(),
            },
            DEST,
        );
        assert_eq!(summary["restored"], true);
        assert!(summary.get("dry_run").is_none());
    }
}
