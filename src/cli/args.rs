//! clap derive 기반 CLI 인자 트리 — PRD §9 인터페이스 스케치에 1:1 대응.
//!
//! 서브커맨드: init / backup / restore / list / verify / prune / status.
//! 핸들러 자체는 후속 태스크가 구현하며, 여기서는 인자 표면(surface)만 정의한다.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

/// MongoDB 백업·복구 CLI.
#[derive(Debug, Parser)]
#[command(
    name = "x-backup",
    version,
    about = "MongoDB 백업·복구 CLI — 풀/증분(oplog), 로컬/원격(S3 호환), 암호화 중심",
    propagate_version = true
)]
pub struct Cli {
    /// config.toml 경로(미지정 시 `XB_CONFIG` 환경변수, 그다음 현재 디렉터리의
    /// `xbackup.toml`/`config.toml`/`.xbackup/config.toml`을 순서대로 자동 탐색).
    ///
    /// 어떤 config를 참조 중인지는 `status`/`doctor` 출력의 `config:` 줄에서 확인할 수 있다.
    /// 시크릿은 config에 평문 저장하지 않고 ENV 참조(uri_env 등)로 주입한다(FR-10).
    #[arg(long, global = true, value_name = "PATH", env = "XB_CONFIG")]
    pub config: Option<PathBuf>,

    /// 출력 설명 언어(en|ko). 라벨·기술용어는 항상 영문이며, 이 옵션은 설명·안내 문구에만
    /// 적용된다. 미지정 시 config `[output].language` → 기본 en.
    #[arg(long, global = true, value_enum, env = "XB_LANG")]
    pub lang: Option<crate::i18n::Lang>,

    /// 로그 상세도를 한 단계씩 올린다(-v, -vv).
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,

    /// 실행할 서브커맨드.
    #[command(subcommand)]
    pub command: Command,
}

/// 백업 유형(full/incr) — PRD §FR-1/§FR-2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum BackupType {
    /// 풀 백업.
    Full,
    /// 증분 백업(oplog 기반).
    Incr,
}

/// 서브커맨드 트리 — PRD §9 스케치 그대로.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// 대화형 마법사로 config.toml을 생성한다.
    Init(InitArgs),
    /// 기존 config.toml의 프로파일을 방향키 TUI로 편집한다(연결 테스트 포함).
    Config,
    /// 백업을 실행한다(풀/증분).
    Backup(BackupArgs),
    /// 백업을 복구한다(풀/PITR/선택적).
    Restore(RestoreArgs),
    /// 가용 백업·증분 체인 카탈로그를 출력한다.
    List(ListArgs),
    /// 백업 무결성을 검증한다(구조/심층/체인).
    Verify(VerifyArgs),
    /// 보존 기준에 따라 오래된 백업을 안전 삭제한다.
    Prune(PruneArgs),
    /// 대상 서버 상태를 점검한다(읽기 전용·무부작용).
    Status(StatusArgs),
    /// config를 정적 점검한다(오프라인·전 프로파일·DB 연결 없음).
    Doctor(DoctorArgs),
    /// 데이터를 육안으로 확인한다 — 컬렉션별 문서 수 + 최신 문서(읽기 전용).
    Peek(PeekArgs),
    /// source→target으로 파일 없이 직접 마이그레이션한다(mongodump|mongorestore).
    Migrate(MigrateArgs),
    /// x-backup 자신을 최신 릴리스로 갱신한다(설치 소스 자동 감지).
    Update(UpdateArgs),
    /// 웹 운영 콘솔을 띄운다(상주 HTTP 서버 — 기본 루프백).
    Serve(ServeArgs),
    /// 내장 스케줄러 — config의 profile.schedule(cron)에 따라 백업을 상주 실행한다.
    Daemon(DaemonArgs),
}

/// `daemon` — 포그라운드 상주 스케줄러(P3-1). 외부 cron 없이 profile별 `schedule`
/// (5필드 cron)에 따라 backup을 실행한다. 실행 단위마다 기존 잠금·exit code 계약을
/// 그대로 따르고, 실패해도 루프는 계속된다(로그 + webhook 알림).
#[derive(Debug, Args)]
pub struct DaemonArgs {
    /// 스케줄 해석 결과(프로파일·다음 발화 시각)만 출력하고 종료한다(무변경).
    #[arg(long)]
    pub dry_run: bool,
    /// systemd 서비스 유닛 파일을 stdout에 출력하고 종료한다(설치는 사용자 몫).
    #[arg(long)]
    pub print_systemd: bool,
    /// 진행/결과를 기계 판독 JSON으로 출력한다(dry-run 전용).
    #[arg(long)]
    pub json: bool,
}

/// `serve` — 웹 운영 콘솔 상주 서버.
///
/// 이 서버는 복호화 개인키와 프로덕션 접속 정보를 상시 보유하므로 인자 표면도 fail-closed다:
/// 기본 바인딩은 루프백이고, 루프백 밖으로 열려면 `--allow-remote`를 명시해야 한다
/// (검증 규칙과 근거는 [`crate::web`] 모듈 헤더).
///
/// `--bind`/`--allow-remote`에는 env 대체를 두지 않는다 — 노출 범위를 정하는 값이 셸 환경에
/// 남은 변수로 조용히 바뀌면 안 된다. state 경로는 표준 `XDG_STATE_HOME`을 이미 따르므로
/// 별도 env 노브를 더하지 않는다.
#[derive(Debug, Args)]
pub struct ServeArgs {
    /// 수신 주소(`<IP>:<PORT>`). IP 리터럴 또는 `localhost`만 받는다(호스트명 불가).
    /// 루프백이 아닌 주소는 `--allow-remote`가 함께 있어야 한다.
    #[arg(long, value_name = "ADDR", default_value = crate::web::DEFAULT_BIND)]
    pub bind: String,
    /// 잡 이력·감사 로그·스케줄이 쌓이는 디렉터리.
    /// 미지정 시 `$XDG_STATE_HOME/x-backup` → 없으면 `~/.local/state/x-backup`.
    #[arg(long, value_name = "DIR")]
    pub state_dir: Option<PathBuf>,
    /// 루프백 밖(예: `0.0.0.0:8787`) 바인딩을 명시적으로 허용한다.
    /// TLS 종단·접근 제한은 앞단 리버스 프록시가 맡아야 한다.
    #[arg(long)]
    pub allow_remote: bool,
}

/// `migrate` — source(프로파일) → target으로 파일 없이 직접 복사.
///
/// 백업이 아니라 복사다 — manifest·체크섬·암호화·PITR는 만들지 않는다. 정확한 시점
/// 일관성/검증 가능한 백업본이 필요하면 `backup` → `restore --target`을 쓴다.
#[derive(Debug, Args)]
pub struct MigrateArgs {
    /// 사용할 프로파일 이름(source 접속 정보).
    #[arg(long, value_name = "NAME", env = "XB_PROFILE")]
    pub profile: String,
    /// 대상(target) MongoDB URI. `--target-profile`과 택일(둘 중 하나 필수).
    #[arg(long, value_name = "MONGO_URI", conflicts_with = "target_profile")]
    pub target: Option<String>,
    /// 대상을 다른 프로파일의 source 접속으로 지정한다(URI 직접 입력 대신).
    /// 같은 config.toml 안의 프로파일 이름.
    #[arg(long, value_name = "NAME")]
    pub target_profile: Option<String>,
    /// 선택적 마이그레이션 — 특정 DB만.
    #[arg(long, value_name = "DB")]
    pub db: Option<String>,
    /// 선택적 마이그레이션 — 특정 컬렉션만. `--db`를 함께 지정해야 한다(H9 — 컬렉션은 한 DB에
    /// 속하므로, `--db` 없이 주면 모든 DB의 동명 컬렉션이 대상이 된다).
    #[arg(long, value_name = "COLL", requires = "db")]
    pub collection: Option<String>,
    /// target의 기존 컬렉션을 복원 전 drop한다(기본 비활성).
    #[arg(long)]
    pub drop: bool,
    /// target에 기존 데이터가 있어도 덮어쓰기를 허용한다(가드레일 해제).
    #[arg(long)]
    pub force: bool,
    /// 실제 전송 없이 계획만 출력(연결·버전·충돌 네임스페이스).
    #[arg(long)]
    pub dry_run: bool,
    /// 진행 표시를 억제하고 요약·경고·에러만 출력(cron/CI).
    #[arg(long, conflicts_with = "progress")]
    pub quiet: bool,
    /// 비-TTY에서도 진행 표시를 강제한다.
    #[arg(long)]
    pub progress: bool,
    /// 진행/결과를 기계 판독 JSON으로 출력한다.
    #[arg(long)]
    pub json: bool,
}

/// `update` — 자기 갱신. brew/cargo 설치는 갱신 명령만 안내, manual 설치는
/// 릴리스 자산 다운로드 + sha256 검증 + 원자적 교체(gk 컨벤션, 외부 바이너리 스폰 없음).
#[derive(Debug, Args)]
pub struct UpdateArgs {
    /// 최신 버전 확인만 하고 설치하지 않는다.
    #[arg(long)]
    pub check: bool,
}

/// `init` — 마법사로 config.toml 생성(FR-10, R18).
#[derive(Debug, Args)]
pub struct InitArgs {
    /// 기존 config.toml을 덮어쓴다.
    #[arg(long)]
    pub force: bool,
}

/// `backup` — PRD §9 backup 플래그 전체.
#[derive(Debug, Args)]
pub struct BackupArgs {
    /// 사용할 프로파일 이름. 생략하면 config의 `default_profile`을 사용한다.
    #[arg(long, value_name = "NAME", env = "XB_PROFILE", default_value = "")]
    pub profile: String,
    /// 백업 유형(full/incr). 미지정 시 config의 기본값을 따른다.
    #[arg(long = "type", value_enum)]
    pub backup_type: Option<BackupType>,
    /// 특정 데이터베이스만 백업(선택적 백업 — --oplog와 병용 불가, FR-1).
    #[arg(long, value_name = "DB")]
    pub db: Option<String>,
    /// 특정 컬렉션만 백업(선택적 백업). `--db`를 함께 지정해야 한다(H9 — 컬렉션은 한 DB에
    /// 속하므로, `--db` 없이 주면 native 엔진이 모든 DB의 동명 컬렉션을 과다 수집한다).
    #[arg(long, value_name = "COLL", requires = "db")]
    pub collection: Option<String>,
    /// 암호화를 끄고 평문으로 백업(명시적 opt-out, FR-5).
    #[arg(long)]
    pub no_encrypt: bool,
    /// 압축 레벨(미지정 시 config 기본값).
    #[arg(long, value_name = "N")]
    pub compress_level: Option<i32>,
    /// 이번 실행만 압축하지 않는다(config `compress = "none"`과 같음).
    #[arg(long, conflicts_with = "compress_level")]
    pub no_compress: bool,
    /// 진행 표시를 억제하고 요약·경고·에러만 출력(cron/CI).
    #[arg(long, conflicts_with = "progress")]
    pub quiet: bool,
    /// 비-TTY에서도 진행 표시를 강제한다.
    #[arg(long)]
    pub progress: bool,
    /// 진행/결과를 기계 판독 JSON으로 출력한다.
    #[arg(long)]
    pub json: bool,
    /// 백업 전 사전 점검(status)을 건너뛴다.
    #[arg(long)]
    pub skip_precheck: bool,
    /// 생명주기 훅(pre/post/on_error)을 이번 실행에서 비활성화한다(PRD-04).
    #[arg(long)]
    pub no_hooks: bool,
    /// 백업 읽기 소스(복제본) URI를 이번 실행에서 지정한다(config source.read_uri 오버라이드,
    /// PRD-05). primary 부하 분리용. 미지정 시 config read_uri → 주 소스 순으로 폴백.
    #[arg(long, value_name = "URI")]
    pub read_source: Option<String>,
    /// 테이블별 내용 다이제스트를 manifest에 기록하지 않는다. 기본(MariaDB/MySQL, PostgreSQL 풀 백업)은 기록하며
    /// 나중에 `verify --against --content`가 복구된 DB의 값이 같은지 대조하는 기준이 된다.
    /// 압축을 끄면 덤프가 CPU에 묶여 다이제스트 계산이 시간에 그대로 더해질 수 있다.
    #[arg(long)]
    pub no_content_digest: bool,
    /// MongoDB(native) 풀 백업에서 컬렉션별 내용 다이제스트를 manifest에 기록한다. MariaDB/MySQL,
    /// PostgreSQL과 달리 기본은 끄며, 문서를 해시하는 시간이 백업에 더해진다(로컬 측정에서 +66%). 기록해 두면
    /// `verify --against --content`가 복구된 컬렉션의 문서 내용을 대조한다.
    #[arg(long, conflicts_with = "no_content_digest")]
    pub content_digest: bool,
    /// 직전 풀 백업보다 행이 이 비율(%) 이상 줄었거나 테이블(컬렉션)이 사라졌으면 경고(exit 4)한다.
    /// 0이면 경고를 끈다(변화 줄은 그대로 표시). 행이 10개 미만이던 테이블의 감소는 무시한다.
    #[arg(
        long,
        value_name = "PERCENT",
        default_value_t = crate::pipeline::rows_delta::DEFAULT_DROP_WARN_PERCENT,
        value_parser = clap::value_parser!(u32).range(0..=100)
    )]
    pub warn_drop_percent: u32,
}

/// `restore` — PRD §9 restore 플래그 전체.
#[derive(Debug, Args)]
pub struct RestoreArgs {
    /// 사용할 프로파일 이름.
    #[arg(long, value_name = "NAME", env = "XB_PROFILE")]
    pub profile: String,
    /// 복구할 백업 ID. 미지정 시 최신 풀 백업을 자동 선택한다(FR-3).
    #[arg(long, value_name = "BACKUP_ID")]
    pub id: Option<String>,
    /// 복구 대상 DB URI(미지정 시 프로파일 source). 타깃 분리 복구용. `--target-profile`과 택일.
    #[arg(long, value_name = "DB_URI", conflicts_with = "target_profile")]
    pub target: Option<String>,
    /// 복구 대상을 다른 프로파일의 source 접속으로 지정한다(URI 직접 입력 대신).
    /// 같은 config.toml 안의 프로파일 이름. `--target`과 택일. 예: `--profile mongo --target-profile dr`.
    #[arg(long, value_name = "NAME")]
    pub target_profile: Option<String>,
    /// 어느 백업 위치에서 읽을지. destination 이름이나 `type#idx`, 또는 설정에 없는 위치
    /// (`local:<경로>`, `s3:<버킷>[/<prefix>]`, `/`·`.`으로 시작하는 경로). 미지정 시 primary.
    #[arg(long, value_name = "NAME|LOCATION")]
    pub from: Option<String>,
    /// PITR 목표 시점(RFC 3339 UTC wall-clock). 이하 최대 oplog ts로 내림 매핑(FR-3).
    #[arg(long, value_name = "TIMESTAMP")]
    pub at: Option<String>,
    /// 선택적 복구 대상(`db.collection`).
    #[arg(long, value_name = "DB.COLLECTION")]
    pub only: Option<String>,
    /// 기존 데이터 덮어쓰기를 허용(프로덕션 가드레일 해제, FR-3).
    #[arg(long)]
    pub force: bool,
    /// 실제 복원 없이 복구 계획만 출력(체인·대상·예상 크기·충돌).
    #[arg(long)]
    pub dry_run: bool,
    /// 복구 사전 점검을 건너뛴다.
    #[arg(long)]
    pub skip_precheck: bool,
    /// 복구 직후 백업의 행 수와 대상 DB를 대조하는 확인을 건너뛴다(대용량이면 항목마다
    /// `COUNT(*)`가 추가로 돌아 시간이 걸린다). 행 수가 기록되지 않은 백업은 어차피 확인하지 않는다.
    #[arg(long)]
    pub no_verify_rows: bool,
    /// 진행 표시를 억제한다(cron/CI).
    #[arg(long, conflicts_with = "progress")]
    pub quiet: bool,
    /// 비-TTY에서도 진행 표시를 강제한다.
    #[arg(long)]
    pub progress: bool,
    /// 진행/결과를 기계 판독 JSON으로 출력한다.
    #[arg(long)]
    pub json: bool,
    /// DB 서버로 복원하는 대신, 백업을 mongodump 레이아웃(`<db>/<coll>.bson` +
    /// `.metadata.json`)으로 이 디렉터리에 추출한다. 서버 없이 `mongorestore <DIR>`로 쓸 수
    /// 있다. native(기본) 풀 백업만 지원. `--target`/`--target-profile`/`--at`과 택일.
    #[arg(
        long = "to-dir",
        value_name = "DIR",
        conflicts_with_all = ["target", "target_profile", "at"]
    )]
    pub to_dir: Option<PathBuf>,
}

/// list 정렬 기준.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Default)]
pub enum ListSort {
    /// 생성 시각(=id, UUID v7). 기본 — 최신이 위.
    #[default]
    Created,
    /// 저장 크기.
    Size,
}

/// `list` — 카탈로그 출력(FR-7, R22).
#[derive(Debug, Args)]
pub struct ListArgs {
    /// 대상 프로파일(미지정 시 default_profile).
    #[arg(long, value_name = "NAME")]
    pub profile: Option<String>,
    /// 정렬 기준(created|size). 기본 created.
    #[arg(long, value_enum, default_value_t = ListSort::Created)]
    pub sort: ListSort,
    /// 오름차순으로 정렬(기본은 내림차순 — 최신/큰 것이 위).
    #[arg(long)]
    pub asc: bool,
    /// 유형 필터(full|incr|orphan).
    #[arg(long = "type", value_name = "T")]
    pub type_filter: Option<String>,
    /// DB 엔진 필터(postgresql|mongodb; pg/mongo 약어 허용).
    #[arg(long, value_name = "E")]
    pub engine: Option<String>,
    /// 출력 개수 제한(정렬·필터 후 상위 N개).
    #[arg(long, value_name = "N")]
    pub limit: Option<usize>,
    /// 결과를 JSON으로 출력한다.
    #[arg(long)]
    pub json: bool,
    /// 어느 백업 위치를 읽을지. destination 이름이나 `type#idx`, 또는 설정에 없는 위치
    /// (`local:<경로>`, `s3:<버킷>[/<prefix>]`, `/`·`.`으로 시작하는 경로). 미지정 시 primary.
    #[arg(long, value_name = "NAME|LOCATION")]
    pub from: Option<String>,
}

/// `verify` — 무결성 검증(FR-7, R12/R13).
#[derive(Debug, Args)]
pub struct VerifyArgs {
    /// 검증할 백업 ID.
    #[arg(long, value_name = "BACKUP_ID")]
    pub id: String,
    /// 심층 검증 — 복호화·압축해제 디코드 확인(개인키 필요, §8.5).
    #[arg(long)]
    pub deep: bool,
    /// 체인 검증 — base+증분 체인 연속성(gap 없음) 확인(PITR 전제).
    #[arg(long)]
    pub chain: bool,
    /// 백업과 DB의 테이블(컬렉션)별 행 수를 비교한다(프로파일 이름 또는 DB URI).
    /// MariaDB/MySQL·PostgreSQL·MongoDB(native) 풀 백업을 지원하며, 대상 DB 종류가 백업과 같아야 한다.
    /// 대상에 항목마다 `COUNT(*)`(MongoDB는 `countDocuments`)를 순차 실행한다.
    /// 운영 DB가 아니라 복구된 DB나 복제본을 가리키는 것을 권장한다.
    #[arg(long, value_name = "PROFILE|URI")]
    pub against: Option<String>,
    /// `--against`로 비교할 항목 이름(쉼표 구분). 미지정 시 백업의 모든 항목.
    /// 이름 형식은 MySQL `table`, PostgreSQL `schema.table`, MongoDB `db.collection`이다.
    #[arg(long, value_name = "NAME", value_delimiter = ',', requires = "against")]
    pub tables: Vec<String>,
    /// MongoDB 대상의 문서 수를 `estimatedDocumentCount`(즉시, 샤드·비정상 종료 뒤에는 부정확할 수
    /// 있음)로 센다. 기본은 정확한 `countDocuments`(컬렉션을 훑는다). 다른 DB 대상에는 쓸 수 없다.
    #[arg(long, requires = "against")]
    pub estimate: bool,
    /// 행 수가 같은 테이블은 대상 DB를 전부 읽어 내용 다이제스트까지 대조한다(`CONTENT`). 백업이
    /// 다이제스트를 기록한 MariaDB/MySQL 풀 백업만 가능하다. `COUNT(*)`보다 훨씬 오래 걸린다.
    #[arg(long, requires = "against")]
    pub content: bool,
    /// 결과를 기계 판독 JSON으로 출력한다.
    #[arg(long)]
    pub json: bool,
    /// 어느 백업 위치를 읽을지. destination 이름이나 `type#idx`, 또는 설정에 없는 위치
    /// (`local:<경로>`, `s3:<버킷>[/<prefix>]`, `/`·`.`으로 시작하는 경로). 미지정 시 primary.
    #[arg(long, value_name = "NAME|LOCATION")]
    pub from: Option<String>,
}

/// `prune` — 보존 관리 안전 삭제(FR-11, R19).
#[derive(Debug, Args)]
pub struct PruneArgs {
    /// 사용할 프로파일 이름.
    #[arg(long, value_name = "NAME", env = "XB_PROFILE")]
    pub profile: String,
    /// 최근 풀백업 N개를 보존한다.
    #[arg(long, value_name = "N")]
    pub keep_full: Option<u32>,
    /// 최근 D일치 백업을 보존한다.
    #[arg(long, value_name = "D")]
    pub keep_days: Option<u32>,
    /// 최신 백업 N벌을 보존한다(체인 단위 누적). 미지정 시 config retention.keep_last.
    #[arg(long, value_name = "N")]
    pub keep_last: Option<u32>,
    /// 복구 보장 윈도우(일) — 지난 N일 임의 시점 복구를 보장한다(경계 base까지 보존, PRD-02).
    #[arg(long, value_name = "N")]
    pub recovery_window_days: Option<u32>,
    /// 최소 이중화 — 어떤 규칙이든 최소 M개 풀 체인은 남긴다(PRD-02).
    #[arg(long, value_name = "M")]
    pub min_redundancy: Option<u32>,
    /// 실제 삭제 없이 삭제 대상 목록만 출력한다.
    #[arg(long)]
    pub dry_run: bool,
    /// 대화형 확인 없이 삭제를 진행한다.
    #[arg(long)]
    pub force: bool,
    /// 계획·결과를 기계 판독 JSON으로 출력한다(stdout 한 덩어리). 사람용 출력은 억제된다.
    #[arg(long)]
    pub json: bool,
    /// 어느 백업 위치를 읽을지. destination 이름이나 `type#idx`, 또는 설정에 없는 위치
    /// (`local:<경로>`, `s3:<버킷>[/<prefix>]`, `/`·`.`으로 시작하는 경로). 미지정 시 primary.
    #[arg(long, value_name = "NAME|LOCATION")]
    pub from: Option<String>,
}

/// `status` — 대상 서버 상태 점검(FR-8, R14).
#[derive(Debug, Args)]
pub struct StatusArgs {
    /// 사용할 프로파일 이름. 생략하면 config의 `default_profile`로 폴백한다(`--all`이면 전체).
    /// `--profile`/`XB_PROFILE`/`default_profile`이 모두 없을 때만 오류다(list/backup과 일관).
    #[arg(long, value_name = "NAME", env = "XB_PROFILE")]
    pub profile: Option<String>,
    /// config의 모든 프로파일을 한 번에 점검한다(한 줄 요약 + 최악 exit code).
    /// `--profile`/`XB_PROFILE`보다 우선한다(둘 다 있으면 --all로 동작 — 워크스페이스
    /// 활성(XB_PROFILE) 중에도 `status --all`이 충돌 없이 동작하도록).
    #[arg(long)]
    pub all: bool,
    /// 결과를 JSON으로 출력한다.
    #[arg(long)]
    pub json: bool,
    /// 라이브 모드 — 주기적으로 갱신하며 변경량(Δ)을 추적한다(Ctrl-C 종료).
    #[arg(long)]
    pub watch: bool,
    /// watch 갱신 주기(초). 기본 1.0.
    #[arg(long, value_name = "SECS", default_value_t = 1.0, requires = "watch")]
    pub interval: f64,
    /// watch를 N회 갱신 후 종료(0=무한, 기본 0). 스크립트·테스트용.
    #[arg(long, value_name = "N", default_value_t = 0, requires = "watch")]
    pub count: u64,
    /// ns별(컬렉션/테이블) 문서 수를 함께 출력한다(읽기 전용 — 신호등 점검과 별개 섹션).
    /// mongo는 사용자 컬렉션, PG는 사용자 테이블을 센다. 연결 실패 프로파일은 건너뛴다.
    #[arg(long = "ns-detail")]
    pub ns_detail: bool,
}

/// `doctor` — config 정적 점검(오프라인). DB 연결 없이 모든 프로파일의 설정 문제를 찾는다.
#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// 특정 프로파일만 점검(미지정 시 config의 모든 프로파일).
    #[arg(long, value_name = "NAME")]
    pub profile: Option<String>,
    /// 결과를 JSON으로 출력한다.
    #[arg(long)]
    pub json: bool,
}

/// `peek` — 데이터 육안 확인(읽기 전용). 컬렉션별 문서 수 + 최신 문서.
#[derive(Debug, Args)]
pub struct PeekArgs {
    /// 사용할 프로파일 이름.
    #[arg(long, value_name = "NAME", env = "XB_PROFILE")]
    pub profile: String,
    /// 특정 네임스페이스만(`db.collection`). 지정 시 그 컬렉션의 최신 N건을 보여준다.
    #[arg(long, value_name = "DB.COLLECTION")]
    pub ns: Option<String>,
    /// 보여줄 최신 문서 수(`--ns` 지정 시 적용, 기본 1).
    #[arg(short = 'n', long, value_name = "N", default_value_t = 1)]
    pub limit: i64,
    /// 결과를 JSON으로 출력한다.
    #[arg(long)]
    pub json: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    /// clap 정의가 내부적으로 일관되는지(중복 플래그·잘못된 구성 없음) 검증한다.
    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    /// 핵심 서브커맨드가 모두 등록되어 있는지 확인한다.
    #[test]
    fn all_subcommands_present() {
        let cmd = Cli::command();
        let names: Vec<_> = cmd.get_subcommands().map(|c| c.get_name()).collect();
        for expected in [
            "init", "backup", "restore", "list", "verify", "prune", "status", "serve",
        ] {
            assert!(names.contains(&expected), "서브커맨드 누락: {expected}");
        }
    }

    /// `serve --help`가 운영자가 알아야 할 세 옵션을 노출한다(`--config`는 전역 플래그라
    /// 서브커맨드 도움말에도 함께 나타나야 한다).
    #[test]
    fn serve_help_exposes_bind_state_dir_and_config() {
        let mut cmd = Cli::command();
        // 전역 플래그(`--config` 등)는 build 시점에 서브커맨드로 전파된다 — build 없이
        // 하위 커맨드를 꺼내면 도움말에 전역 플래그가 빠진 상태로 보인다.
        cmd.build();
        let help = cmd
            .find_subcommand_mut("serve")
            .expect("serve 서브커맨드 없음")
            .render_help()
            .to_string();
        for flag in ["--bind", "--state-dir", "--config", "--allow-remote"] {
            assert!(help.contains(flag), "serve --help에 {flag} 누락:\n{help}");
        }
        // 기본값이 도움말에 보여야 한다 — 어디에 뜨는지 실행 전에 알 수 있어야 한다.
        assert!(
            help.contains(crate::web::DEFAULT_BIND),
            "기본 bind가 도움말에 없다:\n{help}"
        );
    }

    /// backup 서브커맨드가 핵심 플래그를 파싱하는지 검증한다.
    #[test]
    fn backup_parses_core_flags() {
        let cli = Cli::try_parse_from([
            "x-backup",
            "backup",
            "--profile",
            "prod",
            "--type",
            "incr",
            "--no-encrypt",
            "--quiet",
        ])
        .expect("파싱 실패");
        match cli.command {
            Command::Backup(args) => {
                assert_eq!(args.profile, "prod");
                assert_eq!(args.backup_type, Some(BackupType::Incr));
                assert!(args.no_encrypt);
                assert!(args.quiet);
            }
            other => panic!("backup이 아님: {other:?}"),
        }
    }

    /// backup은 --profile 없이 파싱하며 config의 default_profile 해석을 핸들러에 맡긴다.
    #[test]
    fn backup_allows_default_profile() {
        let cli = Cli::try_parse_from(["x-backup", "backup"]).expect("파싱 실패");
        match cli.command {
            Command::Backup(args) => assert!(args.profile.is_empty()),
            other => panic!("backup이 아님: {other:?}"),
        }
    }

    /// --quiet와 --progress는 상호 배타임을 확인한다.
    #[test]
    fn quiet_and_progress_conflict() {
        let result = Cli::try_parse_from([
            "x-backup",
            "backup",
            "--profile",
            "p",
            "--quiet",
            "--progress",
        ]);
        assert!(result.is_err(), "quiet+progress는 충돌해야 함");
    }

    /// H9 — backup `--collection`은 `--db` 없이 쓸 수 없다(컬렉션은 한 DB에 속하므로
    /// `--db` 없으면 native 엔진이 모든 DB의 동명 컬렉션을 과다 수집함).
    #[test]
    fn backup_collection_requires_db() {
        // --collection만 → 거부(usage 오류, exit 2).
        assert!(
            Cli::try_parse_from([
                "x-backup",
                "backup",
                "--profile",
                "p",
                "--collection",
                "users"
            ])
            .is_err(),
            "--collection은 --db 없이 거부되어야 함"
        );
        // --db + --collection → 통과.
        assert!(
            Cli::try_parse_from([
                "x-backup",
                "backup",
                "--profile",
                "p",
                "--db",
                "app",
                "--collection",
                "users",
            ])
            .is_ok(),
            "--db와 함께면 통과해야 함"
        );
        // --db 단독 → 통과(DB만 선택적 백업은 정상).
        assert!(
            Cli::try_parse_from(["x-backup", "backup", "--profile", "p", "--db", "app"]).is_ok(),
            "--db 단독은 통과해야 함"
        );
    }

    /// H9 — migrate `--collection`도 동일하게 `--db`를 요구한다.
    #[test]
    fn migrate_collection_requires_db() {
        assert!(
            Cli::try_parse_from([
                "x-backup",
                "migrate",
                "--profile",
                "p",
                "--target",
                "mongodb://t/db",
                "--collection",
                "users",
            ])
            .is_err(),
            "migrate --collection은 --db 없이 거부되어야 함"
        );
        assert!(
            Cli::try_parse_from([
                "x-backup",
                "migrate",
                "--profile",
                "p",
                "--target",
                "mongodb://t/db",
                "--db",
                "app",
                "--collection",
                "users",
            ])
            .is_ok(),
            "migrate --db와 함께면 통과해야 함"
        );
    }

    /// restore는 `--target`(URI)와 `--target-profile`(프로파일 이름)을 동시에 줄 수 없다(택일).
    #[test]
    fn restore_target_and_target_profile_conflict() {
        // 둘 다 → 거부.
        assert!(
            Cli::try_parse_from([
                "x-backup",
                "restore",
                "--profile",
                "mongo",
                "--target",
                "mongodb://t/db",
                "--target-profile",
                "dr",
            ])
            .is_err(),
            "--target과 --target-profile 동시 지정은 거부되어야 함"
        );
        // --target-profile 단독 → 통과.
        assert!(
            Cli::try_parse_from([
                "x-backup",
                "restore",
                "--profile",
                "mongo",
                "--target-profile",
                "dr",
            ])
            .is_ok(),
            "--target-profile 단독은 통과해야 함"
        );
    }
}
