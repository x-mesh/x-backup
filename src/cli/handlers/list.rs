//! `list` 서브커맨드 핸들러 — 가용 백업·증분 체인 카탈로그(PRD §FR-7, R22).
//!
//! destination의 모든 manifest를 모아 카탈로그를 출력한다. 첫 줄에 store 위치, 각 항목은
//! id·유형(full/incr)·**DB 엔진**(postgresql/mongodb)·생성 시각·저장 크기·체인 상태
//! (ok/broken/incomplete)를 보여주며 기본 최신순으로 정렬한다. manifest 없이 data만 있는
//! 디렉터리는 **orphan**(유령 산출물, pitfall 7-1)으로 표시한다. `--sort`(created|size)·
//! `--asc`·`--type`·`--engine`·`--limit` 필터/정렬과 `--json`을 지원한다.
//!
//! ## 체인 상태 판정
//! - 풀백업: 자신을 base로 한 체인이 연속이면 `ok`, 끊겼으면 `broken`(증분이 없으면 ok).
//! - 증분: 자신이 속한 체인 연속성으로 판정.
//! - incomplete manifest: 항상 `incomplete`(체인 판정과 무관하게 사용 위험 표시).
//!
//! destination은 local/s3 모두 동작한다(동일 [`Storage`](crate::storage::Storage) trait).

use std::path::PathBuf;

use crate::cli::args::{ListArgs, ListSort};
use crate::cli::table::{paint, use_color, Align, Table, BOLD, DIM, RED, YELLOW};
use crate::config::env::collect_overrides_from_process;
use crate::config::merged::MergeInput;
use crate::config::ResolvedConfig;
use crate::engine::mongo::status::human_bytes;
use crate::error::{Result, XBackupError};
use crate::manifest::chain::ChainVerifier;
use crate::manifest::schema::{BackupStatus, BackupType};
use crate::manifest::store::{ManifestStore, DATA_FILE, MANIFEST_FILE};
use crate::manifest::ChainNode;
use crate::pipeline::verify::collect_manifest_ids;
use crate::storage::{LocalFs, Storage, StorageEntry};
/// `list --json` 출력 스키마 버전. 필드 의미가 바뀌면 올린다.
pub const LIST_JSON_SCHEMA: u32 = 1;

/// 카탈로그 한 행(백업 또는 orphan).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogRow {
    /// 백업 ID(또는 orphan 디렉터리명).
    pub id: String,
    /// 백업 유형 문자열(`full`/`incr`/`orphan`).
    pub kind: String,
    /// DB 엔진(`postgresql`/`mongodb`; manifest archive_format으로 판별, orphan은 `-`).
    pub engine: String,
    /// 생성 시각(RFC3339; orphan은 None).
    pub created_at: Option<String>,
    /// 저장 크기(data.bin 바이트). orphan은 실제 data 크기.
    pub stored_size_bytes: u64,
    /// 백업이 담은 전체 행 수(풀 백업 `table_rows`의 합). 기록이 없으면 None.
    pub total_rows: Option<u64>,
    /// 체인 상태(`ok`/`broken`/`incomplete`/`orphan`).
    pub chain_status: String,
    /// base 풀백업 ID(증분만; full/orphan은 None).
    pub base_id: Option<String>,
    /// 증분 요청이 gap으로 풀 승격된 백업인지(`kind`=full + 이 값 true). 표시에서 일반
    /// full과 구분한다 — "증분 했는데 full" 혼란 방지(SC2). `kind`는 `--type` 필터용이라
    /// 손대지 않고 별도 플래그로 둔다.
    pub promoted_from_gap: bool,
}

/// `list` 핸들러 진입점.
pub async fn handle(
    config_path: Option<PathBuf>,
    lang_flag: Option<crate::i18n::Lang>,
    args: ListArgs,
) -> Result<()> {
    // config 부재/읽기 실패나 destination 설정 오류로 activate 전에 끝날 수 있는
    // 경로들도 --lang을 따르도록 미리 잡아 둔다. config가 읽히면 아래에서 다시 정한다.
    crate::i18n::set_active(lang_flag.unwrap_or_default());
    let storage = open_storage(&config_path, &args).await?;
    let all_rows = build_catalog(storage.as_ref()).await?;

    // 컨텍스트(프로파일) 표시 — DB는 행별 DB 칼럼으로 보인다.
    let config_toml = config_path
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok());
    let lang = crate::i18n::activate_from_toml(lang_flag, config_toml.as_deref());
    let profile = resolve_profile_name(args.profile.as_deref(), config_toml.as_deref());
    crate::cli::output::print_run_context(
        &profile,
        None,
        crate::cli::output::context_mode(args.json),
    );

    // 필터 값 검증(정규화) → 필터 → 정렬(기본 최신순) → limit. 표시용 가공이며,
    // exit 경고 판정은 *전체* 카탈로그(all_rows) 기준으로 한다(필터로 문제를 숨기지 않게).
    let type_filter = normalize_type(args.type_filter.as_deref())?;
    let engine_filter = normalize_engine_filter(args.engine.as_deref())?;
    let mut rows: Vec<CatalogRow> = all_rows
        .iter()
        .filter(|r| type_filter.as_deref().is_none_or(|t| r.kind == t))
        .filter(|r| engine_filter.as_deref().is_none_or(|e| r.engine == e))
        .cloned()
        .collect();
    sort_rows(&mut rows, args.sort, args.asc);
    let matched = rows.len();
    if let Some(lim) = args.limit {
        rows.truncate(lim);
    }

    let store_loc = store_location(config_toml.as_deref(), &profile, args.from.as_deref());
    if args.json {
        print_json(&rows, &store_loc);
    } else {
        print_human(&rows, &store_loc, all_rows.len(), matched, lang);
    }

    // broken/incomplete/orphan/corrupt가 하나라도 있으면 경고 동반 성공(exit 4) — 필터와
    // 무관하게 전체 기준으로 알린다(운영자가 문제를 놓치지 않도록). 특히 corrupt(손상 manifest)는
    // 가장 위험하므로 절대 숨기지 않는다(H10).
    let has_warning = all_rows.iter().any(|r| {
        matches!(
            r.chain_status.as_str(),
            "broken" | "incomplete" | "orphan" | "corrupt"
        )
    });
    if has_warning {
        return Err(XBackupError::VerifyWarning(crate::tr!(
            "broken/incomplete/orphan/corrupt entries exist — check with list",
            "broken/incomplete/orphan/corrupt 항목이 있습니다 — list로 확인하세요"
        )));
    }
    Ok(())
}

/// 정렬 — created(=id, UUID v7 시간순) 또는 size. 기본은 내림차순(최신/큰 것이 위).
fn sort_rows(rows: &mut [CatalogRow], sort: ListSort, asc: bool) {
    match sort {
        ListSort::Created => rows.sort_by(|a, b| a.id.cmp(&b.id)),
        ListSort::Size => rows.sort_by(|a, b| {
            a.stored_size_bytes
                .cmp(&b.stored_size_bytes)
                .then(a.id.cmp(&b.id))
        }),
    }
    if !asc {
        rows.reverse();
    }
}

/// `--type` 필터 정규화(full|incr|orphan). 잘못된 값은 Usage 오류.
fn normalize_type(f: Option<&str>) -> Result<Option<String>> {
    match f {
        None => Ok(None),
        Some(t) => {
            let t = t.to_ascii_lowercase();
            match t.as_str() {
                "full" | "incr" | "orphan" => Ok(Some(t)),
                _ => Err(XBackupError::Usage(crate::tr!(
                    "invalid --type value: '{t}' (full|incr|orphan)",
                    "--type 값이 올바르지 않습니다: '{t}'(full|incr|orphan)"
                ))),
            }
        }
    }
}

/// `--engine` 필터 정규화(postgresql|mongodb, pg/mongo 약어 허용). 잘못된 값은 Usage 오류.
fn normalize_engine_filter(f: Option<&str>) -> Result<Option<String>> {
    match f {
        None => Ok(None),
        Some(e) => match e.to_ascii_lowercase().as_str() {
            "postgresql" | "postgres" | "pg" => Ok(Some("postgresql".to_string())),
            "mongodb" | "mongo" => Ok(Some("mongodb".to_string())),
            "mysql" | "mariadb" => Ok(Some("mysql".to_string())),
            other => Err(XBackupError::Usage(crate::tr!(
                "invalid --engine value: '{other}' (postgresql|mongodb|mysql)",
                "--engine 값이 올바르지 않습니다: '{other}'(postgresql|mongodb|mysql)"
            ))),
        },
    }
}

/// destination(store) 위치를 사람용 문자열로 — 표시용(local 경로 또는 s3).
///
/// `prune --json`도 같은 표기를 쓰므로 크레이트 내부에 공개한다(표기 이원화 방지).
pub(crate) fn store_location(
    config_toml: Option<&str>,
    profile: &str,
    from: Option<&str>,
) -> String {
    ResolvedConfig::build(MergeInput {
        config_toml,
        profile_name: profile,
        overrides: &collect_overrides_from_process(),
    })
    .ok()
    .and_then(|r| {
        r.profile
            .select_destination(from)
            .ok()
            .map(|d| d.into_owned())
    })
    .map(|d| match d.r#type.as_deref() {
        Some("local") => d
            .path
            .clone()
            .unwrap_or_else(|| "local(경로 미설정)".to_string()),
        Some("s3") => {
            d.s3.as_ref()
                .and_then(|s| s.bucket.clone())
                .map(|b| format!("s3://{b}"))
                .unwrap_or_else(|| "s3".to_string())
        }
        _ => "(미설정)".to_string(),
    })
    .unwrap_or_else(|| "(해석 불가)".to_string())
}

/// destination의 manifest·orphan을 모아 카탈로그 행을 만든다(Storage 주입 — 테스트 가능).
pub async fn build_catalog(storage: &dyn Storage) -> Result<Vec<CatalogRow>> {
    let store = ManifestStore::new(storage);

    // destination 객체 목록을 한 번만 나열해 orphan·corrupt 크기 조회에 공유한다.
    let entries = storage.list("").await?;

    // 1) manifest를 가진 백업 ID 수집 + 노드 구성(체인 판정용). manifest.json은 존재하나
    //    읽기/파싱에 실패한 것은 **숨기지 않고**(H10) corrupt 행으로 표면화한다 — list는
    //    카탈로그/상태 surface라 가장 위험한 항목을 운영자에게 보여야 한다.
    let ids = collect_manifest_ids(storage).await?;
    let mut manifests = Vec::with_capacity(ids.len());
    let mut corrupt_ids: Vec<String> = Vec::new();
    for id in &ids {
        match store.read(id).await {
            Ok(m) => manifests.push(m),
            Err(e) => {
                tracing::warn!(id = %id, "manifest 읽기/파싱 실패 — 손상(corrupt) 항목으로 표시: {e}");
                corrupt_ids.push(id.clone());
            }
        }
    }
    let nodes: Vec<ChainNode> = manifests.iter().map(ChainNode::from_manifest).collect();

    // 2) 각 백업의 행을 만든다.
    //
    // 체인 판정은 `verify_chain`을 백업마다 부르지 않고 [`ChainVerifier`]를 한 번 만들어
    // 재사용한다. 그 함수는 호출마다 노드 전체를 훑으므로 여기서 반복하면 O(n^2)가 되고,
    // 실측으로 백업 4,000개에 336ms(release)였다 — 그 타입의 doc에 곡선이 있다.
    let mut chains = ChainVerifier::new(&nodes);

    let mut rows = Vec::new();
    for m in &manifests {
        let kind = match m.backup_type {
            BackupType::Full => "full",
            BackupType::Incremental => "incr",
        };
        let chain_status = if matches!(m.status, BackupStatus::Incomplete) {
            "incomplete".to_string()
        } else {
            // 체인 연속성으로 ok/broken 판정. 불리언만 필요하므로 보고서를 복제하지
            // 않는 `is_continuous`를 쓴다(`ChainVerifier::is_continuous` doc 참조).
            if chains.is_continuous(&m.id) {
                "ok".to_string()
            } else {
                "broken".to_string()
            }
        };
        rows.push(CatalogRow {
            id: m.id.clone(),
            kind: kind.to_string(),
            engine: engine_from_archive(m.tool_versions.archive_format.as_deref()).to_string(),
            created_at: Some(m.created_at.clone()),
            stored_size_bytes: m.stored_size_bytes,
            total_rows: m
                .table_rows
                .as_ref()
                .map(|rows| rows.values().fold(0u64, |acc, &n| acc.saturating_add(n))),
            chain_status,
            base_id: m.base_id.clone(),
            promoted_from_gap: m.promoted_from_gap,
        });
    }

    // 3) corrupt 행 — manifest.json은 있으나 읽기/파싱 실패한 백업(H10). data.bin 크기는
    //    객체 목록에서 찾고(없으면 0), chain_status=corrupt로 exit-4 경고에 포함시킨다.
    let data_suffix = format!("/{DATA_FILE}");
    for id in &corrupt_ids {
        let size = entries
            .iter()
            .find(|e| e.path == format!("{id}{data_suffix}"))
            .map(|e| e.size)
            .unwrap_or(0);
        rows.push(CatalogRow {
            id: id.clone(),
            kind: "corrupt".to_string(),
            engine: "-".to_string(), // manifest 파싱 불가 → 엔진 불명.
            created_at: None,
            stored_size_bytes: size,
            total_rows: None,
            chain_status: "corrupt".to_string(),
            base_id: None,
            promoted_from_gap: false,
        });
    }

    // 4) orphan 감지 — manifest 없이 data.bin만 있는 디렉터리(pitfall 7-1).
    let orphans = detect_orphans(&entries, &ids);
    rows.extend(orphans);

    // 5) id(=UUID v7, 시간 정렬 가능)로 정렬해 안정적 출력.
    rows.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(rows)
}

/// manifest가 없는 data.bin 디렉터리를 orphan 행으로 만든다(미리 나열한 `entries` 위에서 순수 판정).
///
/// `known_ids`는 manifest를 가진 백업 ID 집합이다. data.bin은 있으나 manifest가 없는
/// 디렉터리를 유령 산출물로 본다(실패한 백업의 잔재 또는 수동 삭제로 깨진 체인).
fn detect_orphans(entries: &[StorageEntry], known_ids: &[String]) -> Vec<CatalogRow> {
    let data_suffix = format!("/{DATA_FILE}");
    let manifest_suffix = format!("/{MANIFEST_FILE}");

    let mut rows = Vec::new();
    for e in entries {
        // data.bin 경로에서 디렉터리(id)를 추출한다.
        let Some(id) = e
            .path
            .strip_suffix(&data_suffix)
            .filter(|id| !id.is_empty() && !id.contains('/'))
        else {
            continue;
        };
        // manifest가 있으면 orphan이 아니다.
        if known_ids.iter().any(|k| k == id) {
            continue;
        }
        // 같은 list에 manifest.json이 있는데 read만 실패한 경우도 orphan 대신 깨진 manifest로
        // 취급할 수 있으나, manifest 파일이 아예 없는 경우만 orphan으로 좁힌다.
        let has_manifest_file = entries
            .iter()
            .any(|x| x.path == format!("{id}{manifest_suffix}"));
        if has_manifest_file {
            continue;
        }
        rows.push(CatalogRow {
            id: id.to_string(),
            kind: "orphan".to_string(),
            engine: "-".to_string(), // manifest 없음 → 엔진 불명.
            created_at: e.last_modified.clone(),
            stored_size_bytes: e.size,
            total_rows: None,
            chain_status: "orphan".to_string(),
            base_id: None,
            promoted_from_gap: false,
        });
    }
    rows
}

/// config를 읽어 destination=local Storage를 연다.
async fn open_storage(config_path: &Option<PathBuf>, args: &ListArgs) -> Result<Box<dyn Storage>> {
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
    let profile_name = resolve_profile_name(args.profile.as_deref(), config_toml.as_deref());
    let resolved = ResolvedConfig::build(MergeInput {
        config_toml: config_toml.as_deref(),
        profile_name: &profile_name,
        overrides: &overrides,
    })?;

    let dest = resolved.profile.select_destination(args.from.as_deref())?;
    match dest.r#type.as_deref() {
        Some("local") => {}
        Some("s3") => {
            return Err(XBackupError::Usage(crate::tr!(
                "destination type=s3 is not supported yet (t7) — only type=local works",
                "destination type=s3는 아직 미지원입니다(t7) — type=local만 동작"
            )))
        }
        Some(other) => {
            return Err(XBackupError::Config(crate::tr!(
                "unknown destination type: '{other}' (only local is supported)",
                "알 수 없는 destination type: '{other}'(local만 지원)"
            )))
        }
        None => {
            return Err(XBackupError::Config(crate::tr!(
                "destination.type is not set (local is required)",
                "destination.type이 지정되지 않았습니다(local 필요)"
            )))
        }
    }
    let root = dest.path.as_deref().ok_or_else(|| {
        XBackupError::Config(crate::tr!(
            "destination.path is not set (a local path)",
            "destination.path가 지정되지 않았습니다(local 경로)"
        ))
    })?;
    Ok(Box::new(LocalFs::new(root)?))
}

/// `--profile` 우선, 없으면 config.default_profile, 그것도 없으면 "default".
fn resolve_profile_name(cli_profile: Option<&str>, config_toml: Option<&str>) -> String {
    if let Some(p) = cli_profile {
        return p.to_string();
    }
    config_toml
        .and_then(|raw| crate::config::file::Config::from_toml_str(raw).ok())
        .and_then(|c| c.default_profile)
        .unwrap_or_else(|| "default".to_string())
}

/// 사람이 읽는 카탈로그 출력(stdout).
fn print_human(
    rows: &[CatalogRow],
    store_loc: &str,
    total: usize,
    matched: usize,
    lang: crate::i18n::Lang,
) {
    let color = use_color();
    // store 위치를 항상 먼저 보여준다(어디를 보고 있는지).
    println!("{}", paint(&format!("store: {store_loc}"), &[DIM], color));
    if rows.is_empty() {
        if total == 0 {
            println!("{}", lang.sel("No backups found.", "백업이 없습니다."));
        } else {
            println!(
                "{}",
                lang.sel(
                    &format!("No backups match the filter (total {total})."),
                    &format!("필터에 맞는 백업이 없습니다(총 {total}개)."),
                )
            );
        }
        return;
    }
    let mut table = Table::new(
        &[
            "ID", "TYPE", "DB", "CREATED", "SIZE", "ROWS", "CHAIN", "BASE",
        ],
        // SIZE·ROWS는 우측 정렬(숫자), 나머지는 좌측.
        &[
            Align::Left,
            Align::Left,
            Align::Left,
            Align::Left,
            Align::Right,
            Align::Right,
            Align::Left,
            Align::Left,
        ],
    );
    for r in rows {
        // gap 승격 full은 TYPE을 `full(gap)`으로 — 일반 full과 구분(증분→full 폴백 가시화).
        let type_label = if r.promoted_from_gap {
            "full(gap)".to_string()
        } else {
            r.kind.clone()
        };
        let cells = vec![
            r.id.clone(),
            type_label,
            r.engine.clone(), // DB 엔진(postgresql/mongodb)
            short_created(r.created_at.as_deref()),
            human_bytes(r.stored_size_bytes as i64), // raw bytes → "1.9 MiB"
            r.total_rows.map_or("-".to_string(), |n| n.to_string()),
            chain_label(&r.chain_status).to_string(),
            r.base_id.as_deref().unwrap_or("-").to_string(),
        ];
        // 문제 행만 색으로 강조(가시성): broken/corrupt=빨강, incomplete/orphan=노랑, ok=무채색.
        match r.chain_status.as_str() {
            "broken" | "corrupt" => table.row_styled(cells, vec![RED, BOLD]),
            "incomplete" | "orphan" => table.row_styled(cells, vec![YELLOW]),
            _ => table.row(cells),
        }
    }
    // 헤더(첫 줄)는 굵게 — 나머지는 Table이 색·정렬 처리.
    let rendered = table.render("", color);
    match rendered.split_once('\n') {
        Some((head, body)) if color => println!("{}\n{}", paint(head, &[BOLD], true), body),
        _ => println!("{rendered}"),
    }
    // 표시 개수 요약(필터/limit으로 일부만 보일 때).
    let shown = rows.len();
    if shown != total {
        let filtered = if matched != total {
            lang.sel(
                &format!(" · {matched} matched filter"),
                &format!(" · 필터 매칭 {matched}"),
            )
            .to_string()
        } else {
            String::new()
        };
        println!(
            "{}",
            paint(
                lang.sel(
                    &format!("showing {shown} of {total}{filtered}"),
                    &format!("총 {total}개 중 {shown}개 표시{filtered}"),
                ),
                &[DIM],
                color
            )
        );
    }
    // broken/orphan 요약 경고.
    let broken: Vec<&str> = rows
        .iter()
        .filter(|r| r.chain_status == "broken")
        .map(|r| r.id.as_str())
        .collect();
    if !broken.is_empty() {
        println!();
        println!(
            "{} {}",
            lang.sel("warning: broken chain —", "경고: 끊어진 체인 —"),
            broken.join(", ")
        );
        println!(
            "      {}",
            lang.sel(
                "The chain may be broken by a manual deletion. Run verify --chain --id <id> for details.",
                "수동 삭제로 체인이 깨졌을 수 있습니다. verify --chain --id <id>로 상세 확인하세요.",
            )
        );
    }
    let orphans: Vec<&str> = rows
        .iter()
        .filter(|r| r.chain_status == "orphan")
        .map(|r| r.id.as_str())
        .collect();
    if !orphans.is_empty() {
        println!();
        println!(
            "{} {}",
            lang.sel("warning: orphan —", "경고: orphan(유령 산출물) —"),
            orphans.join(", ")
        );
        println!(
            "      {}",
            lang.sel(
                "A data directory without a manifest (possibly leftover from a failed backup).",
                "manifest 없는 data 디렉터리입니다(실패한 백업 잔재 가능).",
            )
        );
    }
}

/// manifest의 archive_format으로 DB 엔진을 판별한다 — 판별은 [`DbKind`]가 단일 진실
/// 원천이다(Phase 1 슬라이스 A, picker와 공유).
///
/// [`DbKind`]: crate::engine::DbKind
fn engine_from_archive(fmt: Option<&str>) -> &'static str {
    crate::engine::DbKind::from_archive_format(fmt).label()
}

/// 생성 시각을 초 단위까지로 축약한다(`2026-06-14 14:56:11`) — RFC3339의 마이크로초·TZ는
/// 카탈로그 가독성을 떨어뜨려 생략한다(없으면 `-`).
fn short_created(s: Option<&str>) -> String {
    match s {
        None => "-".to_string(),
        // "2026-06-14T14:56:11.354264+00:00" → "2026-06-14 14:56:11"(앞 19자).
        Some(ts) => ts.replacen('T', " ", 1).chars().take(19).collect(),
    }
}

/// 체인 상태에 표시 라벨을 붙인다(가독성). 경고 상태는 대문자로 눈에 띄게 한다.
fn chain_label(status: &str) -> &str {
    match status {
        "broken" => "BROKEN",
        "incomplete" => "INCOMPLETE",
        "orphan" => "ORPHAN",
        "corrupt" => "CORRUPT",
        other => other,
    }
}

/// 기계 판독 JSON 출력(stdout). store 위치도 포함한다.
fn print_json(rows: &[CatalogRow], store_loc: &str) {
    let items: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            serde_json::json!({
                "id": r.id,
                "type": r.kind,
                "promoted_from_gap": r.promoted_from_gap,
                "engine": r.engine,
                "created_at": r.created_at,
                "stored_size_bytes": r.stored_size_bytes,
                "total_rows": r.total_rows,
                "chain_status": r.chain_status,
                "base_id": r.base_id,
            })
        })
        .collect();
    // 스키마 버전 — 소비자(웹 콘솔)가 버전으로 파서를 고르고, 모르는 버전에서 조용히
    // 오파싱하는 대신 명확히 실패하게 한다.
    let value = serde_json::json!({
        "schema": LIST_JSON_SCHEMA,
        "store": store_loc,
        "backups": items,
    });
    println!("{value}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::schema::{
        BackupManifest, BackupStatus, BackupType, OplogRange, OplogTimestamp, Topology,
        FORMAT_VERSION,
    };
    use crate::manifest::store::data_path;
    use crate::storage::{BoxAsyncRead, LocalFs};

    fn manifest(id: &str, kind: BackupType, base: Option<&str>) -> BackupManifest {
        BackupManifest {
            format_version: FORMAT_VERSION,
            id: id.to_string(),
            created_at: "2026-06-12T00:00:00Z".into(),
            backup_type: kind,
            base_id: base.map(str::to_string),
            topology: Topology::ReplicaSet,
            server_version: "7.0.35".into(),
            tool_versions: Default::default(),
            selective: false,
            original_size_bytes: 10,
            stored_size_bytes: 10,
            compression: None,
            encryption: None,
            checksum_sha256: "x".into(),
            oplog_range: Some(OplogRange {
                start_ts: OplogTimestamp::new(100, 1),
                end_ts: OplogTimestamp::new(100, 1),
            }),
            oplog_count: None,
            promoted_from_gap: false,
            mysql_binlog: None,
            table_rows: None,
            table_digests: None,
            status: BackupStatus::Complete,
        }
    }

    async fn write_manifest(fs: &LocalFs, m: &BackupManifest) {
        ManifestStore::new(fs).write(m).await.unwrap();
    }

    /// gap 승격 full은 kind=full을 유지하면서 promoted_from_gap=true로 표식된다
    /// (TYPE 표시는 `full(gap)`, `--type full` 필터는 그대로 매칭).
    #[tokio::test]
    async fn catalog_marks_gap_promoted_full() {
        let dir = tempfile::tempdir().unwrap();
        let fs = LocalFs::new(dir.path()).unwrap();
        let mut m = manifest("g1", BackupType::Full, None);
        m.promoted_from_gap = true;
        write_manifest(&fs, &m).await;

        let rows = build_catalog(&fs).await.unwrap();
        let row = rows.iter().find(|r| r.id == "g1").expect("행 존재");
        assert_eq!(row.kind, "full", "필터용 kind는 full 유지");
        assert!(row.promoted_from_gap, "gap 승격 표식");
    }

    /// `table_rows`가 있으면 합계를 `total_rows`로 보이고, 없으면 None이다.
    #[tokio::test]
    async fn catalog_sums_table_rows_into_total_rows() {
        let dir = tempfile::tempdir().unwrap();
        let fs = LocalFs::new(dir.path()).unwrap();
        let mut with_rows = manifest("with", BackupType::Full, None);
        with_rows.table_rows = Some(std::collections::BTreeMap::from([
            ("a".to_string(), 40u64),
            ("b".to_string(), 2u64),
        ]));
        let without_rows = manifest("without", BackupType::Full, None);
        write_manifest(&fs, &with_rows).await;
        write_manifest(&fs, &without_rows).await;

        let rows = build_catalog(&fs).await.unwrap();
        let total = |id: &str| rows.iter().find(|r| r.id == id).unwrap().total_rows;
        assert_eq!(total("with"), Some(42));
        assert_eq!(total("without"), None);
    }

    /// 연속 체인은 모든 행이 ok.
    #[tokio::test]
    async fn catalog_marks_continuous_chain_ok() {
        let dir = tempfile::tempdir().unwrap();
        let fs = LocalFs::new(dir.path()).unwrap();
        let base = manifest("base", BackupType::Full, None);
        let mut i1 = manifest("i1", BackupType::Incremental, Some("base"));
        i1.oplog_range = Some(OplogRange {
            start_ts: OplogTimestamp::new(100, 1),
            end_ts: OplogTimestamp::new(150, 2),
        });
        write_manifest(&fs, &base).await;
        write_manifest(&fs, &i1).await;

        let rows = build_catalog(&fs).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter().all(|r| r.chain_status == "ok"),
            "rows: {rows:?}"
        );
    }

    /// 끊어진 체인(gap)은 broken으로 표시한다.
    #[tokio::test]
    async fn catalog_marks_broken_chain() {
        let dir = tempfile::tempdir().unwrap();
        let fs = LocalFs::new(dir.path()).unwrap();
        let base = manifest("base", BackupType::Full, None);
        let mut i1 = manifest("i1", BackupType::Incremental, Some("base"));
        // gap: base end(100,1)이 아니라 105,0에서 시작.
        i1.oplog_range = Some(OplogRange {
            start_ts: OplogTimestamp::new(105, 0),
            end_ts: OplogTimestamp::new(150, 2),
        });
        write_manifest(&fs, &base).await;
        write_manifest(&fs, &i1).await;

        let rows = build_catalog(&fs).await.unwrap();
        let i1_row = rows.iter().find(|r| r.id == "i1").unwrap();
        assert_eq!(i1_row.chain_status, "broken", "rows: {rows:?}");
    }

    /// incomplete manifest는 incomplete로 표시한다.
    #[tokio::test]
    async fn catalog_marks_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let fs = LocalFs::new(dir.path()).unwrap();
        let mut m = manifest("bk", BackupType::Full, None);
        m.status = BackupStatus::Incomplete;
        write_manifest(&fs, &m).await;

        let rows = build_catalog(&fs).await.unwrap();
        assert_eq!(rows[0].chain_status, "incomplete");
    }

    /// manifest 없는 data 디렉터리는 orphan으로 표시한다(pitfall 7-1).
    #[tokio::test]
    async fn catalog_marks_orphan() {
        let dir = tempfile::tempdir().unwrap();
        let fs = LocalFs::new(dir.path()).unwrap();
        // 정상 백업 하나.
        write_manifest(&fs, &manifest("good", BackupType::Full, None)).await;
        // manifest 없는 data만 있는 유령 디렉터리.
        let ghost: BoxAsyncRead = Box::pin(std::io::Cursor::new(b"orphan data".to_vec()));
        fs.put_stream(&data_path("ghost"), ghost, None)
            .await
            .unwrap();

        let rows = build_catalog(&fs).await.unwrap();
        let orphan = rows.iter().find(|r| r.id == "ghost").unwrap();
        assert_eq!(orphan.kind, "orphan");
        assert_eq!(orphan.chain_status, "orphan");
        assert_eq!(orphan.stored_size_bytes, "orphan data".len() as u64);
    }

    /// H10 — manifest.json은 있으나 파싱 불가한 백업은 **숨기지 않고** corrupt 행으로
    /// 표면화한다(orphan으로 오분류하지 않으며, 정상 백업은 그대로 보인다).
    #[tokio::test]
    async fn catalog_surfaces_corrupt_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let fs = LocalFs::new(dir.path()).unwrap();
        // 정상 백업 하나.
        write_manifest(&fs, &manifest("good", BackupType::Full, None)).await;
        // 손상된 manifest.json(파싱 불가) + data.bin.
        let garbage: BoxAsyncRead =
            Box::pin(std::io::Cursor::new(b"{ not valid json at all".to_vec()));
        fs.put_stream(&format!("bad/{MANIFEST_FILE}"), garbage, None)
            .await
            .unwrap();
        let data: BoxAsyncRead = Box::pin(std::io::Cursor::new(b"some data".to_vec()));
        fs.put_stream(&data_path("bad"), data, None).await.unwrap();

        let rows = build_catalog(&fs).await.unwrap();
        let bad = rows
            .iter()
            .find(|r| r.id == "bad")
            .expect("corrupt 행이 카탈로그에 있어야 함(절대 숨기지 않음)");
        assert_eq!(bad.kind, "corrupt");
        assert_eq!(bad.chain_status, "corrupt");
        assert_eq!(bad.stored_size_bytes, "some data".len() as u64);
        // manifest 파일이 존재하므로 orphan으로 잘못 분류되지 않는다.
        assert_eq!(rows.iter().filter(|r| r.id == "bad").count(), 1);
        // 정상 백업은 그대로 보인다.
        assert!(rows
            .iter()
            .any(|r| r.id == "good" && r.chain_status == "ok"));
    }

    /// 빈 카탈로그도 에러 없이 빈 벡터를 만든다.
    #[tokio::test]
    async fn catalog_empty_is_ok() {
        let dir = tempfile::tempdir().unwrap();
        let fs = LocalFs::new(dir.path()).unwrap();
        let rows = build_catalog(&fs).await.unwrap();
        assert!(rows.is_empty());
    }

    /// resolve_profile_name: CLI > config.default > "default".
    #[test]
    fn profile_name_resolution() {
        assert_eq!(
            resolve_profile_name(Some("cli"), Some("default_profile=\"cfg\"")),
            "cli"
        );
        assert_eq!(
            resolve_profile_name(None, Some("default_profile = \"cfg\"")),
            "cfg"
        );
        assert_eq!(resolve_profile_name(None, None), "default");
    }

    fn multi_dest_config(dir: &std::path::Path) -> String {
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::create_dir_all(dir.join("b")).unwrap();
        format!(
            "[profile.p]\nuri = \"mongodb://127.0.0.1:1/app\"\n\
             [[profile.p.dest]]\nname = \"primary\"\ndest = \"local:{a}\"\n\
             [[profile.p.dest]]\nname = \"offsite\"\ndest = \"local:{b}\"\n",
            a = dir.join("a").display(),
            b = dir.join("b").display(),
        )
    }

    fn list_args(from: Option<&str>) -> ListArgs {
        ListArgs {
            profile: Some("p".to_string()),
            sort: ListSort::Created,
            asc: false,
            type_filter: None,
            engine: None,
            limit: None,
            json: false,
            from: from.map(str::to_string),
        }
    }

    /// 위치를 여럿 둔 프로파일은 단일 `destination` 필드가 비어 있다. 그 필드만 읽던 판본은
    /// "destination.type이 없다"로 실패했다 — primary를 읽고, `--from`으로 다른 위치를 고른다.
    #[tokio::test]
    async fn multi_destination_profile_reads_primary_or_the_chosen_one() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let text = multi_dest_config(dir.path());
        std::fs::write(&config_path, &text).unwrap();

        assert!(open_storage(&Some(config_path.clone()), &list_args(None))
            .await
            .is_ok());
        assert!(
            open_storage(&Some(config_path.clone()), &list_args(Some("offsite")))
                .await
                .is_ok()
        );
        assert_eq!(
            store_location(Some(&text), "p", None),
            dir.path().join("a").display().to_string()
        );
        assert_eq!(
            store_location(Some(&text), "p", Some("offsite")),
            dir.path().join("b").display().to_string()
        );

        let err = open_storage(&Some(config_path), &list_args(Some("nope")))
            .await
            .err()
            .expect("없는 위치 이름은 거부해야 함");
        assert!(
            err.to_string().contains("primary, offsite"),
            "고를 수 있는 이름을 알려야 함: {err}"
        );
    }
}
