use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use eaw_agent::config::{ParseOutcome, parse_arguments, validate_server_url};
use eaw_agent::diff_cache::DiffCache;
use eaw_agent::git::context::{
    current_git_commit, current_git_commit_async, current_git_file_blob,
    current_git_file_blob_async, english_original_at_commit,
};
use eaw_agent::git::history::{file_history_diff, list_file_history};
use eaw_agent::git::recovery::preserve_changed_file;
use eaw_agent::git::{run_git_async, run_git_sync, run_git_sync_bounded};
use eaw_agent::instance_registry::{
    AgentInstanceRecord, acquire_instance_lock, register_instance, unregister_instance,
};
use eaw_agent::localisation::analysis::inspect_localisation_file;
use eaw_agent::localisation::audit::{
    audit_cache_key, audit_localisation, localisation_diff_text, read_audit_pair,
};
use eaw_agent::localisation::key_index::KeyIndexState;
use eaw_agent::localisation::replace_workflow::{
    ExpectedFileHash, apply_key_replacements, preview_key_replacements,
};
use eaw_agent::localisation::scripted::scripted_localisation_definitions;
use eaw_agent::tracked_fs::{
    MAX_TRACKED_TEXT_BYTES, TrackedFsError, assert_canonical_containment, normalise_tracked_path,
    read_tracked_bytes_bounded, read_tracked_text_file, restore_tracked_raw_bytes,
    write_tracked_text_file, write_tracked_text_file_checked,
};
use eaw_core::localisation::language::{ReplacementLanguage, ReplacementMode};
use eaw_core::text::with_utf8_bom;
use serde_json::json;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "eaw-agent-test-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_bom_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    let mut bytes = Vec::with_capacity(3 + content.len());
    bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    bytes.extend_from_slice(content.as_bytes());
    fs::write(path, bytes).expect("write bom file");
}

fn git_ok(repo: &Path, args: &[&str]) -> String {
    let out = run_git_sync(args, repo).expect("run git");
    assert_eq!(
        out.status, 0,
        "git {:?} failed: stdout={} stderr={}",
        args, out.stdout, out.stderr
    );
    out.stdout
}

#[test]
fn config_validates_urls_and_parses_arguments() {
    assert!(validate_server_url("ws://127.0.0.1:3210").is_ok());
    assert!(validate_server_url("ws://localhost:3210").is_ok());
    assert!(validate_server_url("ws://[::1]:3210").is_ok());
    assert!(validate_server_url("wss://hub.example.org/ws").is_ok());
    assert!(validate_server_url("ws://hub.example.org/ws").is_err());
    assert!(validate_server_url("http://127.0.0.1:3210").is_err());
    assert!(validate_server_url("not a url").is_err());

    let tmp = TempDir::new("config");
    let token_path = tmp.path().join("token.txt");
    fs::write(&token_path, "  secret-token-123  \r\n").unwrap();
    let state_dir = tmp.path().join("state");

    let argv: Vec<String> = vec![
        "--repo".into(),
        tmp.path().to_string_lossy().into_owned(),
        "--workspace".into(),
        "main".into(),
        "--server".into(),
        "wss://hub.example.org".into(),
        "--user".into(),
        "Twilight".into(),
        "--color".into(),
        "#112233".into(),
        "--token-file".into(),
        token_path.to_string_lossy().into_owned(),
        "--state".into(),
        state_dir.to_string_lossy().into_owned(),
    ];
    let parsed = parse_arguments(&argv, None).expect("parse args");
    let ParseOutcome::Run(opts) = parsed else {
        panic!("expected Run outcome");
    };
    assert_eq!(opts.server, "wss://hub.example.org");
    assert_eq!(opts.workspace, "main");
    assert!(opts.workspace_explicit);
    assert_eq!(opts.user, "Twilight");
    assert_eq!(opts.color, "#112233");
    assert_eq!(opts.token, "secret-token-123");
    assert_eq!(opts.state, state_dir);

    assert_eq!(
        parse_arguments(&["--help".into()], None).unwrap(),
        ParseOutcome::Help
    );
    assert!(parse_arguments(&["--unknown".into()], None).is_err());
    assert!(parse_arguments(&["--server".into()], None).is_err());
}

#[test]
fn instance_registry_enforces_lock_and_safe_unregister() {
    let tmp = TempDir::new("instance");
    let state = tmp.path().join("state");

    let lock1 = acquire_instance_lock(&state).expect("first lock");
    let lock2 = acquire_instance_lock(&state);
    assert!(lock2.is_err());
    assert_eq!(lock2.unwrap_err().kind(), std::io::ErrorKind::AddrInUse);

    let reg = register_instance(&state, "ws://127.0.0.1:3210", tmp.path(), "0.9.0")
        .expect("register instance");
    let saved: AgentInstanceRecord =
        serde_json::from_str(&fs::read_to_string(&reg.target).unwrap()).unwrap();
    assert_eq!(saved.schema, 1);
    assert_eq!(saved.pid, std::process::id());
    assert_eq!(saved.version, "0.9.0");

    // Overwrite startedAt to simulate another owner; unregister must not remove it.
    let mut other = saved.clone();
    other.started_at = "1999-01-01T00:00:00.000Z".into();
    fs::write(&reg.target, serde_json::to_string(&other).unwrap()).unwrap();
    unregister_instance(&reg);
    assert!(reg.target.exists(), "must not delete foreign registration");

    // Restore original and unregister cleanly.
    fs::write(&reg.target, serde_json::to_string(&saved).unwrap()).unwrap();
    unregister_instance(&reg);
    assert!(!reg.target.exists());

    drop(lock1);
    let _lock3 = acquire_instance_lock(&state).expect("reacquire lock after drop");
}

#[test]
fn tracked_fs_verifies_scope_preserves_bom_crlf_and_guards_writes() {
    let tmp = TempDir::new("tracked-fs");
    let repo = tmp.path();
    let ru_file = repo.join("localisation/russian/sample_l_russian.yml");
    let outside = repo.join("README.md");
    fs::write(&outside, "readme").unwrap();
    write_bom_file(&ru_file, "l_russian:\r\n key_a:0 \"Привет\"\r\n");

    let rel = normalise_tracked_path(repo, &ru_file).expect("normalise tracked");
    assert_eq!(rel, "localisation/russian/sample_l_russian.yml");

    assert!(matches!(
        normalise_tracked_path(repo, &outside),
        Err(TrackedFsError::OutsideScope(_))
    ));
    assert!(matches!(
        normalise_tracked_path(repo, &repo.join("localisation/russian/../../README.md")),
        Err(TrackedFsError::OutsideScope(_))
    ));

    let raw = read_tracked_text_file(repo, &ru_file).expect("read tracked");
    assert!(raw.starts_with('\u{FEFF}'));
    let (bounded_rel, bounded_bytes) =
        read_tracked_bytes_bounded(repo, &ru_file, 1024).expect("bounded read");
    assert_eq!(bounded_rel, rel);
    assert_eq!(&bounded_bytes[0..3], &[0xEF, 0xBB, 0xBF]);

    // Stale expected_text fails with ExternalChange.
    let err = write_tracked_text_file(
        repo,
        &ru_file,
        "l_russian:\n key_a:0 \"Новое\"\n",
        Some("l_russian:\n key_a:0 \"Другое\"\n"),
        || true,
    )
    .unwrap_err();
    assert!(matches!(err, TrackedFsError::ExternalChange(_)));

    // Cancelled write leaves file untouched.
    let cancelled = write_tracked_text_file(
        repo,
        &ru_file,
        "l_russian:\n key_a:0 \"Отменено\"\n",
        Some("l_russian:\n key_a:0 \"Привет\"\n"),
        || false,
    )
    .expect("cancelled write");
    assert!(!cancelled);

    // Valid atomic write preserves BOM (when caller passes with_utf8_bom) and CRLF.
    let updated = write_tracked_text_file(
        repo,
        &ru_file,
        &with_utf8_bom("l_russian:\n key_a:0 \"Обновлено\"\n"),
        Some("l_russian:\n key_a:0 \"Привет\"\n"),
        || true,
    )
    .expect("atomic write");
    assert!(updated);
    let after_bytes = fs::read(&ru_file).unwrap();
    assert_eq!(&after_bytes[0..3], &[0xEF, 0xBB, 0xBF]);
    let after_str = std::str::from_utf8(&after_bytes[3..]).unwrap();
    assert_eq!(after_str, "l_russian:\r\n key_a:0 \"Обновлено\"\r\n");

    // Re-writing identical content is a no-op.
    let unchanged = write_tracked_text_file(
        repo,
        &ru_file,
        &with_utf8_bom("l_russian:\n key_a:0 \"Обновлено\"\n"),
        None,
        || true,
    )
    .expect("unchanged write");
    assert!(!unchanged);
}

#[tokio::test]
async fn git_history_context_and_recovery_work_on_real_repo() {
    let tmp = TempDir::new("git");
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");
    fs::create_dir_all(&repo).unwrap();

    git_ok(&repo, &["init", "-b", "main"]);
    git_ok(&repo, &["config", "user.name", "Test User"]);
    git_ok(&repo, &["config", "user.email", "test@example.com"]);

    let old_ru = repo.join("localisation/russian/old_l_russian.yml");
    let en = repo.join("localisation/english/old_l_english.yml");
    write_bom_file(
        &old_ru,
        "l_russian:\n hero_name:0 \"Старый герой\"\n hero_name_extra:0 \"Лишний\"\n",
    );
    write_bom_file(
        &en,
        "l_english:\n hero_name:0 \"Old Hero\"\n hero_name_extra:0 \"Extra\"\n",
    );
    git_ok(&repo, &["add", "."]);
    git_ok(&repo, &["commit", "-m", "Initial localisation"]);
    let commit1 = current_git_commit(&repo).expect("commit1");

    // Create a detached/side branch commit that is NOT an ancestor of main HEAD.
    git_ok(&repo, &["checkout", "-b", "side"]);
    write_bom_file(&old_ru, "l_russian:\n hero_name:0 \"Побочная ветка\"\n");
    git_ok(&repo, &["add", "."]);
    git_ok(&repo, &["commit", "-m", "Side commit"]);
    let side_commit = current_git_commit(&repo).expect("side commit");
    git_ok(&repo, &["checkout", "main"]);

    // Rename Russian file on main and update content.
    let new_ru = repo.join("localisation/russian/new_l_russian.yml");
    git_ok(
        &repo,
        &[
            "mv",
            "localisation/russian/old_l_russian.yml",
            "localisation/russian/new_l_russian.yml",
        ],
    );
    write_bom_file(
        &new_ru,
        "l_russian:\n hero_name:0 \"Новый герой\"\n hero_name_extra:0 \"Лишний\"\n",
    );
    git_ok(&repo, &["add", "."]);
    git_ok(&repo, &["commit", "-m", "Rename and update hero"]);
    let commit2 = current_git_commit_async(&repo).await.expect("commit2");
    assert_ne!(commit1, commit2);

    // Blob lookup succeeds on tracked file and rejects traversal.
    let blob_sync =
        current_git_file_blob(&repo, "localisation/russian/new_l_russian.yml").expect("blob sync");
    let blob_async = current_git_file_blob_async(&repo, "localisation/russian/new_l_russian.yml")
        .await
        .expect("blob async");
    assert_eq!(blob_sync, blob_async);
    assert!(current_git_file_blob(&repo, "localisation/english/../../README.md").is_err());

    // History follows rename and supports pagination.
    let page1 = list_file_history(&repo, "localisation/russian/new_l_russian.yml", None, 0, 1)
        .expect("page1");
    assert_eq!(page1.entries.len(), 1);
    assert!(page1.has_more);
    assert_eq!(
        page1.entries[0].historical_path,
        "localisation/russian/new_l_russian.yml"
    );

    let full = list_file_history(&repo, "localisation/russian/new_l_russian.yml", None, 0, 10)
        .expect("full history");
    assert_eq!(full.entries.len(), 2);
    assert!(!full.has_more);
    assert_eq!(
        full.entries[1].historical_path,
        "localisation/russian/old_l_russian.yml"
    );

    // History diff across rename works, while non-ancestor side commit is rejected.
    let diff = file_history_diff(
        &repo,
        "localisation/russian/new_l_russian.yml",
        &commit1,
        Some("localisation/russian/old_l_russian.yml"),
        Some(&commit2),
        Some("localisation/russian/new_l_russian.yml"),
    )
    .expect("history diff");
    assert!(diff.base_text.contains("Старый герой"));
    assert!(diff.head_text.contains("Новый герой"));

    assert!(
        file_history_diff(
            &repo,
            "localisation/russian/new_l_russian.yml",
            &side_commit,
            Some("localisation/russian/old_l_russian.yml"),
            None,
            None,
        )
        .is_err()
    );

    // English original lookup matches exact key only (not hero_name_extra).
    let en_res = english_original_at_commit(&repo, "hero_name", &commit2)
        .await
        .expect("english original");
    assert_eq!(en_res.matches.len(), 1);
    assert_eq!(en_res.matches[0].text, "Old Hero");

    // Recovery does nothing on clean file, writes backup once modified.
    assert_eq!(
        preserve_changed_file(
            &repo,
            &state,
            "localisation/russian/new_l_russian.yml",
            &new_ru
        )
        .expect("clean recovery"),
        None
    );
    write_bom_file(
        &new_ru,
        "l_russian:\n hero_name:0 \"Несохранённая правка\"\n",
    );
    let backup = preserve_changed_file(
        &repo,
        &state,
        "localisation/russian/new_l_russian.yml",
        &new_ru,
    )
    .expect("dirty recovery")
    .expect("backup path");
    assert!(backup.exists());
    assert!(
        fs::read_to_string(&backup)
            .unwrap()
            .contains("Несохранённая правка")
    );
}

#[tokio::test]
async fn diff_cache_round_trips_self_cleans_corrupt_and_prunes_lru() {
    let tmp = TempDir::new("diff-cache");
    let cache = DiffCache::with_limits(tmp.path().join("cache"), 1024 * 1024, 2, 1024);

    assert!(cache.get("audit", "k1").is_none());
    assert!(cache.set("audit", "k1", &json!({"v": 1})).await.unwrap());
    assert_eq!(cache.get("audit", "k1"), Some(json!({"v": 1})));

    // Entry exceeding maximum_entry_bytes is declined.
    let huge = json!({"payload": "x".repeat(2048)});
    assert!(!cache.set("audit", "huge", &huge).await.unwrap());
    assert!(cache.get("audit", "huge").is_none());

    // Corrupt file is deleted on read.
    let corrupt_path = cache.target("audit", "bad");
    fs::write(&corrupt_path, b"not-gzip-data").unwrap();
    assert!(cache.get("audit", "bad").is_none());
    assert!(!corrupt_path.exists());

    // Add two more entries with slight mtime separation so LRU prunes oldest (k1).
    thread::sleep(Duration::from_millis(25));
    assert!(cache.set("audit", "k2", &json!({"v": 2})).await.unwrap());
    thread::sleep(Duration::from_millis(25));
    assert!(cache.set("audit", "k3", &json!({"v": 3})).await.unwrap());

    let stats = cache.stats().unwrap();
    assert_eq!(stats.entries, 2);
    assert!(cache.get("audit", "k1").is_none());
    assert_eq!(cache.get("audit", "k2"), Some(json!({"v": 2})));
    assert_eq!(cache.get("audit", "k3"), Some(json!({"v": 3})));

    let before_clear = cache.clear().await.unwrap();
    assert_eq!(before_clear.entries, 2);
    assert_eq!(cache.stats().unwrap().entries, 0);
}

#[test]
fn localisation_analysis_scripted_index_audit_and_replace_workflow() {
    let tmp = TempDir::new("loc-suite");
    let repo = tmp.path();

    // 1. Byte diagnostics (BOM + UTF-8).
    let ok_ru = repo.join("localisation/russian/events_l_russian.yml");
    let ok_en = repo.join("localisation/english/events_l_english.yml");
    let bad_ru = repo.join("localisation/russian/broken_l_russian.yml");
    write_bom_file(
        &ok_ru,
        "l_russian:\n greet:0 \"Привет, [Root.GetWrong]!\" # заметка\n dup_key:0 \"Один\"\n dup_key:0 \"Два\"\n ru_only:0 \"Только в RU\"\n",
    );
    write_bom_file(
        &ok_en,
        "l_english:\n greet:0 \"Hello, [Root.GetName]!\"\n dup_key:0 \"One\"\n en_only:0 \"English only\"\n",
    );
    fs::write(&bad_ru, [0x6C, 0x5F, 0xFF, 0xFE]).unwrap();

    let ok_diag =
        inspect_localisation_file(repo, Path::new("localisation/russian/events_l_russian.yml"))
            .expect("ok diag");
    assert!(ok_diag.diagnostics.is_empty());

    let bad_diag = inspect_localisation_file(repo, &bad_ru).expect("bad diag");
    let codes: Vec<&str> = bad_diag
        .diagnostics
        .iter()
        .map(|d| d.code.as_str())
        .collect();
    assert_eq!(codes, vec!["disk-missing-utf8-bom", "disk-invalid-utf8"]);

    // 2. Scripted localisation lexer.
    let scripted_ok = scripted_localisation_definitions(
        "# comment\ndefined_text = {\n  name = GetCustomTitle\n  text = { localization_key = foo }\n}\n",
        "common/scripted_localisation/test.txt",
    );
    assert!(scripted_ok.complete);
    assert_eq!(scripted_ok.definitions.len(), 1);
    assert_eq!(scripted_ok.definitions[0].name, "GetCustomTitle");

    let scripted_unclosed = scripted_localisation_definitions(
        "defined_text = { name = Broken ",
        "common/scripted_localisation/broken.txt",
    );
    assert!(!scripted_unclosed.complete);

    let scripted_file = repo.join("common/scripted_localisation/mod_scripted.txt");
    fs::create_dir_all(scripted_file.parent().unwrap()).unwrap();
    fs::write(
        &scripted_file,
        "defined_text = {\n  name = GetPonyRank\n}\n",
    )
    .unwrap();

    // 3. Key index incremental refresh.
    let mut index_state = KeyIndexState::default();
    let (idx1, changed1) = index_state.refresh(repo).expect("first refresh");
    assert!(changed1);
    assert!(idx1.complete);
    assert!(idx1.languages["russian"].keys.contains(&"greet".to_owned()));
    assert!(
        idx1.languages["english"]
            .keys
            .contains(&"en_only".to_owned())
    );
    assert_eq!(idx1.scripted.definitions.len(), 1);
    assert_eq!(idx1.scripted.definitions[0].name, "GetPonyRank");

    let (_idx2, changed2) = index_state.refresh(repo).expect("second refresh");
    assert!(!changed2);

    thread::sleep(Duration::from_millis(25));
    write_bom_file(
        &ok_en,
        "l_english:\n greet:0 \"Hello, [Root.GetName]!\"\n dup_key:0 \"One\"\n en_only:0 \"English only\"\n added_key:0 \"Added\"\n",
    );
    let (idx3, changed3) = index_state.refresh(repo).expect("third refresh");
    assert!(changed3);
    assert!(
        idx3.languages["english"]
            .keys
            .contains(&"added_key".to_owned())
    );

    // 4. RU/EN Audit.
    let pair = read_audit_pair(repo, Path::new("localisation/russian/events_l_russian.yml"))
        .expect("read pair");
    let key_a = audit_cache_key(&pair);
    let key_b = audit_cache_key(&pair);
    assert_eq!(key_a, key_b);

    let report = audit_localisation(repo, Path::new("localisation/russian/events_l_russian.yml"))
        .expect("audit");
    assert_eq!(report.missing_in_pair, vec!["ru_only"]);
    assert!(report.missing_in_current.contains(&"en_only".to_owned()));
    assert_eq!(report.duplicates_current.len(), 1);
    assert_eq!(report.duplicates_current[0].key, "dup_key");
    assert!(!report.structure_matches);
    assert_eq!(report.russian_inline_comments.len(), 1);
    assert_eq!(report.russian_inline_comments[0].text, "# заметка");
    let greet_row = report.rows.iter().find(|r| r.key == "greet").unwrap();
    assert_eq!(greet_row.status, "ok");
    assert!(!greet_row.technical_issues.is_empty());

    // 5. Key replacement workflow (language-filtered preview + role-checked atomic apply).
    let batch = "\
# Оригинал :
greet:0 \"Should be skipped in Russian mode\"
# Перевод:
ru_only:0 \"Обновлённый русский текст\"
";
    let preview_ru = preview_key_replacements(
        repo,
        batch,
        ReplacementLanguage::Russian,
        ReplacementMode::LanguageFiltered,
    )
    .expect("preview ru");
    assert!(preview_ru.errors.is_empty());
    assert_eq!(preview_ru.changes.len(), 1);
    assert_eq!(preview_ru.changes[0].key, "ru_only");
    assert_eq!(
        preview_ru.ignored_entries.as_ref().map(Vec::len),
        Some(1),
        "# Оригинал : section must skip English entry"
    );

    // mod-contributor cannot edit Russian files.
    let mod_roles = vec!["mod-contributor".to_owned()];
    assert!(
        apply_key_replacements(
            repo,
            &mod_roles,
            batch,
            &preview_ru.files,
            ReplacementLanguage::Russian,
            ReplacementMode::LanguageFiltered,
        )
        .is_err()
    );

    // Stale expected hash is rejected even for translator role.
    let translator_roles = vec!["translator".to_owned()];
    let stale = vec![ExpectedFileHash {
        path: preview_ru.files[0].path.clone(),
        hash: "0".repeat(64),
    }];
    assert!(
        apply_key_replacements(
            repo,
            &translator_roles,
            batch,
            &stale,
            ReplacementLanguage::Russian,
            ReplacementMode::LanguageFiltered,
        )
        .is_err()
    );

    // Valid apply updates the file and keeps UTF-8 BOM.
    let applied = apply_key_replacements(
        repo,
        &translator_roles,
        batch,
        &preview_ru.files,
        ReplacementLanguage::Russian,
        ReplacementMode::LanguageFiltered,
    )
    .expect("apply ru");
    assert_eq!(applied.changed_keys, 1);
    assert_eq!(applied.changed_files, 1);
    let updated_bytes = fs::read(&ok_ru).unwrap();
    assert_eq!(&updated_bytes[0..3], &[0xEF, 0xBB, 0xBF]);
    assert!(
        std::str::from_utf8(&updated_bytes[3..])
            .unwrap()
            .contains("Обновлённый русский текст")
    );
}

#[tokio::test]
async fn regression_unicode_paths_streaming_git_limits_quotepath_cp1251_and_nbsp() {
    // 1. Canonical containment requires exact directory casing (prevents repo vs Repo confusion)
    // while handling drive-letter casing, verbatim prefix, and Unicode ('İ').
    let root = Path::new(r"\\?\C:\İstanbul\Repo");
    let same_case = Path::new(r"c:/İstanbul/Repo/localisation/russian/test_l_russian.yml");
    let rel =
        assert_canonical_containment(root, same_case, same_case).expect("exact unicode match");
    assert_eq!(rel, "localisation/russian/test_l_russian.yml");

    let diff_case = Path::new(r"c:/İstanbul/repo/localisation/russian/test_l_russian.yml");
    assert!(matches!(
        assert_canonical_containment(root, diff_case, diff_case),
        Err(TrackedFsError::OutsideScope(_))
    ));

    // 1b. Relative paths resolve against repo_root (never CWD), output > MAX_TRACKED_TEXT_BYTES
    // is rejected before staging, canonical-path guard runs on open handle, and raw rollback
    // preserves mixed CRLF/LF byte-for-byte.
    let tmp_fs = TempDir::new("rel-and-rollback");
    let mixed_rel = Path::new("localisation/english/mixed_l_english.yml");
    let mixed_abs = tmp_fs.path().join(mixed_rel);
    fs::create_dir_all(mixed_abs.parent().unwrap()).unwrap();
    let mixed_original = b"\xEF\xBB\xBFl_english:\r\n a:0 \"One\"\n b:0 \"Two\"\r\n";
    fs::write(&mixed_abs, mixed_original).unwrap();

    // Reading via repo-relative path works even though CWD is not tmp_fs.
    let rel_text = read_tracked_text_file(tmp_fs.path(), mixed_rel).expect("repo-relative read");
    assert!(rel_text.contains("a:0 \"One\""));

    // Canonical guard rejects write when caller denies canonical target.
    let denied = write_tracked_text_file_checked(
        tmp_fs.path(),
        mixed_rel,
        &with_utf8_bom("l_english:\n a:0 \"Changed\"\n b:0 \"Two\"\n"),
        None,
        |actual_rel| {
            assert_eq!(actual_rel, "localisation/english/mixed_l_english.yml");
            Err(TrackedFsError::OutsideScope("role denied".into()))
        },
        |_| Ok(true),
        |_| Ok(true),
    );
    assert!(matches!(denied, Err(TrackedFsError::OutsideScope(_))));

    // Output exceeding MAX_TRACKED_TEXT_BYTES is rejected before write.
    let oversized = format!(
        "l_english:\n a:0 \"{}\"\n",
        "x".repeat(MAX_TRACKED_TEXT_BYTES as usize)
    );
    assert!(write_tracked_text_file(tmp_fs.path(), mixed_rel, &oversized, None, || true).is_err());

    // Write valid change, then verify receipt rejects mismatched canonical_rel and
    // raw-byte rollback restores exact mixed CRLF/LF bytes on matching receipt.
    let updated_text = "l_english:\n a:0 \"Updated\"\n b:0 \"Two\"\n";
    let receipt = write_tracked_text_file_checked(
        tmp_fs.path(),
        mixed_rel,
        &with_utf8_bom(updated_text),
        None,
        |_| Ok(()),
        |_| Ok(true),
        |_| Ok(true),
    )
    .expect("write mixed")
    .expect("receipt");
    let mut wrong_receipt = receipt.clone();
    wrong_receipt.canonical_rel = "localisation/english/other_l_english.yml".into();
    assert!(matches!(
        restore_tracked_raw_bytes(tmp_fs.path(), mixed_rel, mixed_original, &wrong_receipt),
        Err(TrackedFsError::IdentityChanged(_))
    ));
    assert!(
        restore_tracked_raw_bytes(tmp_fs.path(), mixed_rel, mixed_original, &receipt)
            .expect("raw rollback")
    );
    assert_eq!(fs::read(&mixed_abs).unwrap(), mixed_original);

    // 1c. DiffCache async read & stats run cleanly via spawn_blocking.
    let async_cache = DiffCache::new(tmp_fs.path().join("async-cache"));
    assert!(
        async_cache
            .set("ns", "k", &json!({"ok": true}))
            .await
            .unwrap()
    );
    assert_eq!(
        async_cache.get_async("ns", "k").await,
        Some(json!({"ok": true}))
    );
    assert_eq!(async_cache.stats_async().await.unwrap().entries, 1);

    // 2. Unicode NBSP indent preserved in localisation_diff_text (JS /\s*/u parity).
    let diff_text = localisation_diff_text("l_russian:\n\u{00A0}key_a:0 \"Значение\"\n");
    assert_eq!(diff_text, "l_localisation:\n\u{00A0}key_a: \"…\"\n");

    // 3. CP1251/invalid UTF-8 comment inside scripted_localisation still parses definitions.
    let tmp = TempDir::new("regression");
    let repo = tmp.path();
    let scripted_path = repo.join("common/scripted_localisation/cp1251.txt");
    fs::create_dir_all(scripted_path.parent().unwrap()).unwrap();
    let mut raw_script = b"# \xCF\xF0\xE8\xE2\xE5\xF2\n".to_vec();
    raw_script.extend_from_slice(b"defined_text = {\n  name = GetCp1251Safe\n}\n");
    fs::write(&scripted_path, raw_script).unwrap();

    let mut idx_state = KeyIndexState::default();
    let (idx, _) = idx_state.refresh(repo).expect("refresh with cp1251 script");
    assert!(idx.scripted.complete);
    assert_eq!(idx.scripted.definitions.len(), 1);
    assert_eq!(idx.scripted.definitions[0].name, "GetCp1251Safe");

    // 4. Cyrillic filenames in Git history + english_original_at_commit + streaming stdout cap.
    git_ok(repo, &["init", "-b", "main"]);
    git_ok(repo, &["config", "user.name", "Test User"]);
    git_ok(repo, &["config", "user.email", "test@example.com"]);
    let cyr_ru_1 = repo.join("localisation/russian/старый_l_russian.yml");
    let cyr_en = repo.join("localisation/english/оригинал_l_english.yml");
    write_bom_file(
        &cyr_ru_1,
        "l_russian:\n cyr_key:0 \"Один\"\n cyr_same_1:0 \"Общая строка один\"\n cyr_same_2:0 \"Общая строка два\"\n",
    );
    write_bom_file(
        &cyr_en,
        "l_english:\n cyr_key:0 \"Cyrillic File English\"\n",
    );
    git_ok(repo, &["add", "."]);
    git_ok(repo, &["commit", "-m", "Add cyrillic files"]);

    git_ok(
        repo,
        &[
            "mv",
            "localisation/russian/старый_l_russian.yml",
            "localisation/russian/новый_l_russian.yml",
        ],
    );
    write_bom_file(
        &repo.join("localisation/russian/новый_l_russian.yml"),
        "l_russian:\n cyr_key:0 \"Два\"\n cyr_same_1:0 \"Общая строка один\"\n cyr_same_2:0 \"Общая строка два\"\n",
    );
    git_ok(repo, &["add", "."]);
    git_ok(repo, &["commit", "-m", "Rename cyrillic file"]);
    let head = current_git_commit(repo).expect("head sha");

    let hist = list_file_history(
        repo,
        "localisation/russian/новый_l_russian.yml",
        None,
        0,
        10,
    )
    .expect("cyrillic history");
    assert_eq!(hist.entries.len(), 2);
    assert_eq!(
        hist.entries[1].historical_path,
        "localisation/russian/старый_l_russian.yml"
    );

    let en_orig = english_original_at_commit(repo, "cyr_key", &head)
        .await
        .expect("cyrillic english lookup");
    assert_eq!(en_orig.matches.len(), 1);
    assert_eq!(
        en_orig.matches[0].file,
        "localisation/english/оригинал_l_english.yml"
    );
    assert_eq!(en_orig.matches[0].text, "Cyrillic File English");

    // Streaming stdout limit rejects oversized output without buffering unbounded bytes.
    let sync_err = run_git_sync_bounded(&["log"], repo, 8).unwrap_err();
    assert_eq!(sync_err.kind(), std::io::ErrorKind::InvalidData);
    let async_err = run_git_async(&["log"], repo, Duration::from_secs(5), 8)
        .await
        .unwrap_err();
    assert_eq!(async_err.kind(), std::io::ErrorKind::InvalidData);
}
