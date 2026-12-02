// Fix round 1, finding F1: what happens to a page note while its Save is still filing. Written by the tester.
//
// Child of `meeting_note`; everything goes through its entry points (`get`, `draft`,
// `save`, `discard`, `items_deleted`) and `core::delete_past_items`, with a hand-built
// `NoteEnv`. Save is held mid-filing by a git `pre-commit` hook in a temp vault: the hook
// touches a marker file (so the test knows Save is filing) and waits for a release file.
// Temp folders only: never the real Meetily database or the real vault.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use sqlx::SqlitePool;
use tempfile::TempDir;
use tokio::task::JoinHandle;

use super::super::claude_cli::ClaudeOutcome;
use super::super::core::{delete_past_items, TitleChoice};
use super::super::history::{self, HistoryHandle};
use super::super::lanes::Runner;
use super::super::AssistantHandle;
use super::{discard, draft, get, items_deleted, new_handle, save, MeetingNoteOut, NoteEnv, NOTHING_TO_SAVE};
use crate::database::repositories::assistant_items::tests::{add_meeting_at, test_pool};
use crate::database::repositories::assistant_items::{AssistantItem, AssistantItemsRepository};

// ---------------------------------------------------------------------------
// Fixtures (copied from tests/meeting_note.rs)
// ---------------------------------------------------------------------------

const REPLY: &str = "=== SLUG ===\ntest-mac-canned-note\n=== TITLE ===\nStorage Discovery\n=== PROJECT ===\nmission-control\n=== NOTE ===\n## Summary\n\nCanned note.";

const DENNIS_ID: &str = "m-dennis";
const DENNIS_TITLE: &str = "PNC - Catch up w/ Dennis to discuss next customer meeting agenda";
const DENNIS_CREATED: &str = "2026-12-02T15:35:47Z";

const SAVE_TITLE: &str = "PNC - Agenda planning 12/2/26";
const DISCARD_TITLE: &str = "Dennis agenda sync";

fn row(id: &str, kind: &str, question: &str, answer: &str, how: &str) -> AssistantItem {
    AssistantItem {
        id: id.to_string(),
        kind: kind.to_string(),
        call_time: 5.0,
        shown_at: "2026-12-02T15:36:00Z".to_string(),
        question: question.to_string(),
        lead: String::new(),
        bullets: Vec::new(),
        why: String::new(),
        source: String::new(),
        phase: String::new(),
        changed_lines: Vec::new(),
        answer: answer.to_string(),
        answered_how: how.to_string(),
        answered_call_time: if answer.is_empty() { None } else { Some(9.0) },
        owner: String::new(),
        owner_name: String::new(),
        due: String::new(),
    }
}

fn git_vault() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let st = std::process::Command::new("git").arg("-C").arg(dir.path()).args(args).status().unwrap();
        assert!(st.success(), "git {args:?}");
    };
    run(&["init", "-q"]);
    run(&["config", "user.email", "t@example.com"]);
    run(&["config", "user.name", "T"]);
    std::fs::create_dir_all(dir.path().join("Wiki/Projects")).unwrap();
    std::fs::write(dir.path().join("Wiki/Projects/mission-control.md"), "# MC\n").unwrap();
    run(&["add", "-A"]);
    run(&["commit", "-q", "-m", "seed"]);
    dir
}

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn tc(text: &str, edited: bool) -> Option<TitleChoice> {
    Some(TitleChoice { text: text.to_string(), edited })
}

/// Creates the release file when dropped, so a failing test never leaves a commit waiting.
struct ReleaseOnDrop(PathBuf);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, "");
    }
}

struct Rig {
    env: NoteEnv,
    pool: SqlitePool,
    events: Arc<StdMutex<Vec<MeetingNoteOut>>>,
    runs: Arc<AtomicUsize>,
    history: HistoryHandle,
    vault: TempDir,
    marker: PathBuf,
    release_file: PathBuf,
    _release_guard: ReleaseOnDrop,
    _signals: TempDir,
    _work: TempDir,
    _folder: TempDir,
    _read_dir: TempDir,
    _codes: TempDir,
}

impl Rig {
    /// The Dennis meeting with an answered question and an open one, a page draft
    /// that has landed `ready`, and a vault whose commit waits for `release()`.
    async fn new() -> Rig {
        let pool = test_pool().await;
        sqlx::query("CREATE TABLE transcripts (id TEXT PRIMARY KEY, meeting_id TEXT NOT NULL, transcript TEXT NOT NULL, timestamp TEXT NOT NULL, audio_start_time REAL)")
            .execute(&pool)
            .await
            .unwrap();
        let events: Arc<StdMutex<Vec<MeetingNoteOut>>> = Arc::new(StdMutex::new(Vec::new()));
        let runs = Arc::new(AtomicUsize::new(0));
        let runner: Runner = {
            let runs = runs.clone();
            Arc::new(move |_turn, _on_delta, _register| {
                let runs = runs.clone();
                Box::pin(async move {
                    runs.fetch_add(1, Ordering::SeqCst);
                    ClaudeOutcome { session_id: None, text: REPLY.to_string(), error: None }
                })
            })
        };
        let vault = git_vault();
        let work = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let read_dir = tempfile::tempdir().unwrap();
        let codes = tempfile::tempdir().unwrap();
        let signals = tempfile::tempdir().unwrap();
        let marker = signals.path().join("filing-started");
        let release_file = signals.path().join("release");
        let history = history::new_handle();
        let sink = events.clone();
        let env = NoteEnv {
            pool: pool.clone(),
            notes: new_handle(),
            history: history.clone(),
            runner: Some(runner),
            vault_root: vault.path().to_path_buf(),
            read_dirs: vec![read_dir.path().to_path_buf()],
            model: "model-under-test".to_string(),
            effort: "effort-under-test".to_string(),
            work_root: work.path().to_path_buf(),
            codes_file: codes.path().join("no-such-codes.json"),
            dry_run: false,
            emit: Arc::new(move |o| sink.lock().unwrap().push(o)),
        };
        let rig = Rig {
            env,
            pool,
            events,
            runs,
            history,
            vault,
            marker,
            release_file: release_file.clone(),
            _release_guard: ReleaseOnDrop(release_file),
            _signals: signals,
            _work: work,
            _folder: folder,
            _read_dir: read_dir,
            _codes: codes,
        };

        add_meeting_at(&rig.pool, DENNIS_ID, DENNIS_TITLE, Some(rig._folder.path().to_str().unwrap()), DENNIS_CREATED).await;
        for (i, (t, start)) in [("Morning Dennis.", 1.0), ("Let's plan the agenda.", 4.0)].iter().enumerate() {
            sqlx::query("INSERT INTO transcripts (id, meeting_id, transcript, timestamp, audio_start_time) VALUES (?, ?, ?, ?, ?)")
                .bind(format!("{DENNIS_ID}-t{i}"))
                .bind(DENNIS_ID)
                .bind(*t)
                .bind("2026-12-02T15:35:47Z")
                .bind(*start)
                .execute(&rig.pool)
                .await
                .unwrap();
        }
        AssistantItemsRepository::replace_for_meeting(
            &rig.pool,
            DENNIS_ID,
            &[
                row("a1", "question", "Who owns the agenda?", "Dennis owns it.", "call"),
                row("q2", "question", "Which customer is next?", "", ""),
            ],
        )
        .await
        .unwrap();

        // The commit hook: say "filing", then wait for the release file (bounded, so it can never hang).
        let hook = format!(
            "#!/bin/sh\ntouch \"{}\"\ni=0\nwhile [ ! -e \"{}\" ] && [ $i -lt 200 ]; do sleep 0.1; i=$((i+1)); done\n[ -e \"{}\" ]\n",
            rig.marker.display(),
            rig.release_file.display(),
            rig.release_file.display()
        );
        let hook_path = rig.vault.path().join(".git/hooks/pre-commit");
        std::fs::create_dir_all(hook_path.parent().unwrap()).unwrap();
        std::fs::write(&hook_path, hook).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        // The page draft lands ready (the hook only fires on a commit, which a draft never makes).
        draft(&rig.env, DENNIS_ID).await.expect("draft starts");
        for _ in 0..500 {
            if rig.states().iter().any(|s| s == "ready") {
                return rig;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the draft never became ready; events: {:?}", rig.states());
    }

    fn release(&self) {
        std::fs::write(&self.release_file, "").unwrap();
    }

    fn states(&self) -> Vec<String> {
        self.events.lock().unwrap().iter().filter(|e| e.meeting_id == DENNIS_ID).map(|e| e.state.clone()).collect()
    }

    /// Waits (bounded) until the commit hook says Save is filing.
    async fn wait_filing(&self) {
        for _ in 0..500 {
            if self.marker.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("Save never reached the vault commit (no commit hook marker); events: {:?}", self.states());
    }

    async fn db_title(&self) -> String {
        sqlx::query_scalar::<_, String>("SELECT title FROM meetings WHERE id = ?")
            .bind(DENNIS_ID)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    fn note_files(&self) -> Vec<PathBuf> {
        let dir = self.vault.path().join("_sources/meetings");
        let Ok(rd) = std::fs::read_dir(&dir) else { return Vec::new() };
        rd.filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                let n = p.file_name().unwrap().to_string_lossy().to_string();
                n.ends_with(".md") && !n.ends_with("_transcript.md")
            })
            .collect()
    }

    fn commits(&self) -> String {
        git_out(self.vault.path(), &["rev-list", "--count", "HEAD"])
    }

    /// Final state is `saved` after the last event, and stays so over a short settle
    /// (a late redraft landing would turn it back into ready or drafting).
    async fn assert_stays_saved(&self) {
        for _ in 0..10 {
            let last = self.events.lock().unwrap().iter().rev().find(|e| e.meeting_id == DENNIS_ID).cloned();
            assert_eq!(last.expect("an event was sent").state, "saved", "last event; events: {:?}", self.states());
            assert_eq!(get(&self.env, DENNIS_ID).await.unwrap().state, "saved", "events: {:?}", self.states());
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }
}

/// Awaits a spawned task with a timeout, so a hang fails instead of hanging.
async fn done<T>(what: &str, h: JoinHandle<T>) -> T {
    match tokio::time::timeout(Duration::from_secs(20), h).await {
        Ok(r) => r.unwrap(),
        Err(_) => panic!("{what} did not finish within 20s"),
    }
}

fn spawn_save(env: &NoteEnv, title: Option<TitleChoice>) -> JoinHandle<Result<super::super::core::SavedNote, String>> {
    let env = env.clone();
    tokio::spawn(async move { save(&env, DENNIS_ID, Some("mission-control".to_string()), title).await })
}

// ---------------------------------------------------------------------------
// 1. Delete during Save
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_during_save_leaves_one_filed_note_and_a_saved_state() {
    let rig = Rig::new().await;
    assert_eq!(rig.runs.load(Ordering::SeqCst), 1, "the first draft is one runner call");

    let saving = spawn_save(&rig.env, None);
    rig.wait_filing().await;

    // The Assistant tab's delete, in the order api_delete_meeting_assistant_items uses.
    let deleting = {
        let env = rig.env.clone();
        let handle = AssistantHandle::with_history(rig.history.clone());
        tokio::spawn(async move {
            let r = delete_past_items(&handle, &env.pool, DENNIS_ID, vec!["a1".to_string()], |_| {}).await;
            items_deleted(&env, DENNIS_ID).await;
            r
        })
    };
    // Give the delete time to act while the commit is still held (bounded; a fix may make it wait).
    for _ in 0..50 {
        let rows = AssistantItemsRepository::list_for_meeting(&rig.pool, DENNIS_ID).await.unwrap();
        if !rows.iter().any(|r| r.id == "a1") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    rig.release();

    let saved = done("Save", saving).await.expect("Save returns Ok");
    assert_eq!(done("the delete", deleting).await, Ok(1), "the delete reports one row removed");
    assert!(Path::new(&saved.note_path).exists(), "the note file is in the vault: {}", saved.note_path);

    rig.assert_stays_saved().await;
    assert_eq!(rig.note_files().len(), 1, "one note file: {:?}", rig.note_files());
    // GOAL.md: a delete rewrites a filed vault note and commits it again.
    assert_eq!(rig.commits(), "3", "the seed, one filing commit and one items-deleted commit");
    let filed = std::fs::read_to_string(&saved.note_path).unwrap();
    assert!(!filed.contains("Dennis owns it."), "the deleted answer is gone from the filed note:\n{filed}");
    assert!(!filed.contains("Who owns the agenda?"), "the deleted question is gone from the filed note:\n{filed}");
    assert_eq!(rig.runs.load(Ordering::SeqCst), 1, "the runner was called once in the whole test");
    let rows = AssistantItemsRepository::list_for_meeting(&rig.pool, DENNIS_ID).await.unwrap();
    assert!(!rows.iter().any(|r| r.id == "a1"), "the delete still removed the row");
    assert!(rows.iter().any(|r| r.id == "q2"), "the other row stays");
}

// ---------------------------------------------------------------------------
// 2. Discard during Save
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn discard_during_save_keeps_the_save_and_its_title() {
    let rig = Rig::new().await;

    let saving = spawn_save(&rig.env, tc(SAVE_TITLE, true));
    rig.wait_filing().await;

    let discarding = {
        let env = rig.env.clone();
        tokio::spawn(async move { discard(&env, DENNIS_ID, tc(DISCARD_TITLE, true)).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    rig.release();

    let saved = done("Save", saving).await.expect("Save returns Ok");
    let _ = done("Discard", discarding).await;

    rig.assert_stays_saved().await;
    assert_eq!(rig.db_title().await, SAVE_TITLE, "the meeting carries Save's title, not Discard's");
    assert_eq!(rig.note_files().len(), 1, "one note file: {:?}", rig.note_files());
    let note = std::fs::read_to_string(&saved.note_path).unwrap();
    assert_eq!(note.lines().next(), Some(format!("# {SAVE_TITLE}").as_str()), "{note}");
    assert_eq!(rig.commits(), "2", "one filing commit");
    assert_eq!(rig.runs.load(Ordering::SeqCst), 1);
}

// ---------------------------------------------------------------------------
// 3. Second Save during Save
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_save_during_save_is_refused_and_files_once() {
    let rig = Rig::new().await;

    let first = spawn_save(&rig.env, None);
    rig.wait_filing().await;

    let second = spawn_save(&rig.env, None);
    tokio::time::sleep(Duration::from_millis(300)).await;
    rig.release();

    let first = done("the first Save", first).await;
    let second = done("the second Save", second).await;
    let saved = first.expect("the first Save returns Ok");
    assert_eq!(second.unwrap_err(), NOTHING_TO_SAVE, "the second Save is refused");
    assert!(Path::new(&saved.note_path).exists());

    rig.assert_stays_saved().await;
    assert_eq!(rig.note_files().len(), 1, "exactly one note file: {:?}", rig.note_files());
    assert_eq!(rig.commits(), "2", "exactly one filing commit");
}
