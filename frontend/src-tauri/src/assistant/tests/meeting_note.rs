// Locked tests for the meeting page note (assistant/meeting_note.rs).
// Child of `meeting_note`; everything goes through its entry points
// (`get`, `draft`, `save`, `discard`, `items_deleted`) with a hand-built `NoteEnv`.
// Temp folders only: never the real Meetily database or the real vault.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use chrono::{DateTime, Datelike, Local};
use sqlx::SqlitePool;
use tempfile::TempDir;
use tokio::sync::Semaphore;

use super::super::claude_cli::{ClaudeOutcome, ClaudeTurn, WRITE_TOOLS};
use super::super::core::TitleChoice;
use super::super::history::{self, HistoryHandle};
use super::super::lanes::Runner;
use super::super::note;
use super::{
    discard, draft, get, items_deleted, new_handle, save, FiledOut, MeetingNoteOut, NoteEnv, ALREADY_FILED, EVENT,
    NOTHING_TO_SAVE, NOT_FOUND, NO_CLAUDE, NO_TRANSCRIPT,
};
use crate::database::repositories::assistant_items::tests::{add_meeting_at, test_pool};
use crate::database::repositories::assistant_items::{AssistantItem, AssistantItemsRepository};
use crate::database::repositories::assistant_meta::AssistantMetaRepository;

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

/// The test-Mac stand-in's reply shape.
const REPLY: &str = "=== SLUG ===\ntest-mac-canned-note\n=== TITLE ===\nStorage Discovery\n=== PROJECT ===\nmission-control\n=== NOTE ===\n## Summary\n\nCanned note.";
const BODY: &str = "## Summary\n\nCanned note.";
const SECOND_REPLY: &str = "=== SLUG ===\nsecond-draft-slug\n=== TITLE ===\nSecond Topic\n=== PROJECT ===\nnone\n=== NOTE ===\n## Summary\n\nSecond note.";
const NO_NOTE_MARKER_REPLY: &str = "=== SLUG ===\nhalf-a-reply\n";

const TS_ID: &str = "m-ts";
const TS_NAME: &str = "Meeting 25_11_26_11_03_31";
// Far from today (2026-12-02) in any time zone, so a note dated "today" cannot pass.
const TS_CREATED: &str = "2026-11-25T15:00:00Z";
const TS_LINES: [(&str, f64); 2] = [("Good morning team.", 1.0), ("Kick off the storage review.", 4.0)];

const DENNIS_ID: &str = "m-dennis";
const DENNIS_TITLE: &str = "PNC - Catch up w/ Dennis to discuss next customer meeting agenda";
const DENNIS_CREATED: &str = "2026-12-02T15:35:47Z";

fn local(created: &str) -> DateTime<Local> {
    DateTime::parse_from_rfc3339(created).unwrap().with_timezone(&Local)
}
fn ymd(created: &str) -> String {
    local(created).format("%Y-%m-%d").to_string()
}
fn mdy(created: &str) -> String {
    let d = local(created);
    format!("{}/{}/{}", d.month(), d.day(), d.year() % 100)
}

enum Reply {
    Text(String),
    Fail(String),
}
fn text(s: &str) -> Reply {
    Reply::Text(s.to_string())
}

fn row(id: &str, kind: &str, question: &str, answer: &str, how: &str) -> AssistantItem {
    AssistantItem {
        id: id.to_string(),
        kind: kind.to_string(),
        call_time: 5.0,
        shown_at: "2026-11-25T15:01:00Z".to_string(),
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

/// A temp git vault with one project page, like core's `git_vault()`.
fn git_vault() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let st = std::process::Command::new("git").arg("-C").arg(dir.path()).args(args).status().unwrap();
        assert!(st.success(), "git {args:?}");
    };
    run(&["init", "-q"]);
    run(&["config", "user.email", "t@example.com"]);
    run(&["config", "user.name", "T"]);
    std::fs::create_dir_all(dir.path().join("wiki/Projects")).unwrap();
    std::fs::write(dir.path().join("wiki/Projects/mission-control.md"), "# MC\n").unwrap();
    run(&["add", "-A"]);
    run(&["commit", "-q", "-m", "seed"]);
    dir
}

fn git_out(dir: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct Rig {
    env: NoteEnv,
    pool: SqlitePool,
    events: Arc<StdMutex<Vec<MeetingNoteOut>>>,
    calls: Arc<StdMutex<Vec<ClaudeTurn>>>,
    finished: Arc<AtomicUsize>,
    gate: Arc<Semaphore>,
    history: HistoryHandle,
    vault: TempDir,
    work: TempDir,
    folder: TempDir,
    read_dir: TempDir,
    _codes: TempDir,
}

impl Rig {
    /// `gated`: every runner call waits until `release` lets it finish.
    async fn new(replies: Vec<Reply>, gated: bool) -> Rig {
        let pool = test_pool().await;
        sqlx::query("CREATE TABLE transcripts (id TEXT PRIMARY KEY, meeting_id TEXT NOT NULL, transcript TEXT NOT NULL, timestamp TEXT NOT NULL, audio_start_time REAL)")
            .execute(&pool)
            .await
            .unwrap();
        let events: Arc<StdMutex<Vec<MeetingNoteOut>>> = Arc::new(StdMutex::new(Vec::new()));
        let calls: Arc<StdMutex<Vec<ClaudeTurn>>> = Arc::new(StdMutex::new(Vec::new()));
        let finished = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Semaphore::new(if gated { 0 } else { 10_000 }));
        let queue: Arc<StdMutex<VecDeque<Reply>>> = Arc::new(StdMutex::new(replies.into_iter().collect()));
        let runner: Runner = {
            let (calls, finished, gate, queue) = (calls.clone(), finished.clone(), gate.clone(), queue.clone());
            Arc::new(move |turn, _on_delta, _register| {
                let (calls, finished, gate, queue) = (calls.clone(), finished.clone(), gate.clone(), queue.clone());
                Box::pin(async move {
                    calls.lock().unwrap().push(turn);
                    let reply = queue.lock().unwrap().pop_front();
                    gate.acquire().await.unwrap().forget();
                    finished.fetch_add(1, Ordering::SeqCst);
                    match reply {
                        Some(Reply::Fail(e)) => ClaudeOutcome { session_id: None, text: String::new(), error: Some(e) },
                        Some(Reply::Text(t)) => ClaudeOutcome { session_id: None, text: t, error: None },
                        None => ClaudeOutcome { session_id: None, text: REPLY.to_string(), error: None },
                    }
                })
            })
        };
        let vault = git_vault();
        let work = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let read_dir = tempfile::tempdir().unwrap();
        let codes = tempfile::tempdir().unwrap();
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
        Rig { env, pool, events, calls, finished, gate, history, vault, work, folder, read_dir, _codes: codes }
    }

    async fn meeting(&self, id: &str, title: &str, created: &str, lines: &[(&str, f64)]) {
        add_meeting_at(&self.pool, id, title, Some(self.folder.path().to_str().unwrap()), created).await;
        for (i, (t, start)) in lines.iter().enumerate() {
            sqlx::query("INSERT INTO transcripts (id, meeting_id, transcript, timestamp, audio_start_time) VALUES (?, ?, ?, ?, ?)")
                .bind(format!("{id}-t{i}"))
                .bind(id)
                .bind(*t)
                .bind("2026-11-25T15:00:00Z")
                .bind(*start)
                .execute(&self.pool)
                .await
                .unwrap();
        }
    }

    /// The default meeting: automatic name, dated 2026-11-25 UTC, two transcript lines.
    async fn ts(&self) {
        self.meeting(TS_ID, TS_NAME, TS_CREATED, &TS_LINES).await;
    }

    async fn rows(&self, id: &str, rows: &[AssistantItem]) {
        AssistantItemsRepository::replace_for_meeting(&self.pool, id, rows).await.unwrap();
    }

    fn release(&self, n: usize) {
        self.gate.add_permits(n);
    }

    fn states(&self, id: &str) -> Vec<String> {
        self.events.lock().unwrap().iter().filter(|e| e.meeting_id == id).map(|e| e.state.clone()).collect()
    }
    fn count(&self, id: &str, state: &str) -> usize {
        self.states(id).iter().filter(|s| s.as_str() == state).count()
    }
    fn all_events(&self) -> Vec<MeetingNoteOut> {
        self.events.lock().unwrap().clone()
    }
    fn n_calls(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
    fn call(&self, i: usize) -> ClaudeTurn {
        self.calls.lock().unwrap()[i].clone()
    }

    async fn wait_state(&self, id: &str, state: &str, times: usize) {
        for _ in 0..1000 {
            if self.count(id, state) >= times {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no {times} x {state} event for {id}; events: {:?}", self.states(id));
    }
    async fn wait_calls(&self, n: usize) {
        for _ in 0..1000 {
            if self.n_calls() >= n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the runner was called {} times, wanted {n}", self.n_calls());
    }
    /// Waits until `n` runner calls have finished, then gives their landings a
    /// window to (wrongly) change something. The caller asserts nothing changed.
    async fn finished_then_quiet(&self, n: usize) {
        for _ in 0..1000 {
            if self.finished.load(Ordering::SeqCst) >= n {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(self.finished.load(Ordering::SeqCst) >= n, "the runner never finished {n} calls");
        for _ in 0..8 {
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }

    /// Draft and wait for the landing: the meeting's note is `ready`.
    async fn ready(&self, id: &str) {
        let before = self.count(id, "ready");
        draft(&self.env, id).await.expect("draft starts");
        self.wait_state(id, "ready", before + 1).await;
    }

    async fn db_title(&self, id: &str) -> String {
        sqlx::query_scalar::<_, String>("SELECT title FROM meetings WHERE id = ?")
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    fn assert_vault_untouched(&self) {
        assert!(!self.vault.path().join("_sources").exists(), "nothing filed in the vault");
        assert_eq!(std::fs::read_to_string(self.vault.path().join("wiki/Projects/mission-control.md")).unwrap(), "# MC\n");
        assert_eq!(git_out(self.vault.path(), &["status", "--porcelain"]), "", "vault working tree is clean");
        assert_eq!(git_out(self.vault.path(), &["rev-list", "--count", "HEAD"]), "1", "no new commit");
    }
    fn assert_folder_untouched(&self) {
        assert_eq!(std::fs::read_dir(self.folder.path()).unwrap().count(), 0, "the meeting folder stays empty");
    }
}

fn tc(text: &str, edited: bool) -> Option<TitleChoice> {
    Some(TitleChoice { text: text.to_string(), edited })
}

// ---------------------------------------------------------------------------
// get: idle, not found, filed
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_with_no_entry_is_idle_and_carries_the_meeting_facts() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    let out = get(&rig.env, TS_ID).await.unwrap();
    assert_eq!(out.meeting_id, TS_ID);
    assert_eq!(out.state, "idle");
    assert_eq!(out.meeting_title, TS_NAME);
    assert!(!out.live_meeting);
    assert_eq!(out.markdown, "");
    assert_eq!(out.error, None);
    assert_eq!(out.filed, None);
    assert!(rig.all_events().is_empty(), "get sends no event");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_for_a_meeting_with_no_row_is_not_found() {
    let rig = Rig::new(vec![], false).await;
    assert_eq!(get(&rig.env, "nope").await.unwrap_err(), NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_shows_the_database_name_now() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    sqlx::query("UPDATE meetings SET title = 'Renamed in the sidebar' WHERE id = ?").bind(TS_ID).execute(&rig.pool).await.unwrap();
    assert_eq!(get(&rig.env, TS_ID).await.unwrap().meeting_title, "Renamed in the sidebar");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn table_filed_row_get_shows_filed_with_where_it_sits() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    AssistantMetaRepository::set_filed(&rig.pool, TS_ID, Some("mission-control"), "/v/note-a.md", "/v/note-a_transcript.md", "2026-11-26T09:00:00Z")
        .await
        .unwrap();
    let out = get(&rig.env, TS_ID).await.unwrap();
    assert_eq!(out.state, "filed");
    assert_eq!(
        out.filed,
        Some(FiledOut {
            project: Some("mission-control".to_string()),
            note_path: "/v/note-a.md".to_string(),
            filed_at: "2026-11-26T09:00:00Z".to_string()
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn table_filed_row_with_no_project_has_no_project_in_filed() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    AssistantMetaRepository::set_filed(&rig.pool, TS_ID, None, "/v/note-b.md", "/v/note-b_transcript.md", "2026-11-26T10:00:00Z").await.unwrap();
    let out = get(&rig.env, TS_ID).await.unwrap();
    assert_eq!(out.state, "filed");
    assert_eq!(out.filed.unwrap().project, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn table_filed_row_draft_save_and_discard() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    AssistantMetaRepository::set_filed(&rig.pool, TS_ID, None, "/v/n.md", "/v/t.md", "2026-11-26T10:00:00Z").await.unwrap();
    assert_eq!(draft(&rig.env, TS_ID).await.unwrap_err(), ALREADY_FILED);
    assert_eq!(save(&rig.env, TS_ID, None, None).await.unwrap_err(), NOTHING_TO_SAVE);
    discard(&rig.env, TS_ID, None).await.unwrap();
    assert_eq!(get(&rig.env, TS_ID).await.unwrap().state, "filed");
    assert!(rig.all_events().is_empty(), "no event for any of the three");
    assert_eq!(rig.n_calls(), 0);
}

// ---------------------------------------------------------------------------
// Draft refusals, in order
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusal_1_no_meeting_row_comes_first() {
    let mut rig = Rig::new(vec![], false).await;
    rig.env.runner = None;
    assert_eq!(draft(&rig.env, "ghost").await.unwrap_err(), NOT_FOUND);
    assert!(rig.all_events().is_empty());
    assert!(rig.env.notes.lock().unwrap().is_empty(), "no entry made");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusal_2_filed_beats_no_transcript_and_no_claude() {
    let mut rig = Rig::new(vec![], false).await;
    rig.env.runner = None;
    rig.meeting(TS_ID, TS_NAME, TS_CREATED, &[]).await;
    AssistantMetaRepository::set_filed(&rig.pool, TS_ID, None, "/v/n.md", "/v/t.md", "2026-11-26T10:00:00Z").await.unwrap();
    assert_eq!(draft(&rig.env, TS_ID).await.unwrap_err(), ALREADY_FILED);
    assert!(rig.all_events().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusal_3_no_transcript_beats_no_claude() {
    let mut rig = Rig::new(vec![], false).await;
    rig.env.runner = None;
    rig.meeting(TS_ID, TS_NAME, TS_CREATED, &[]).await;
    assert_eq!(draft(&rig.env, TS_ID).await.unwrap_err(), NO_TRANSCRIPT);
    assert!(rig.all_events().is_empty());
    assert_eq!(get(&rig.env, TS_ID).await.unwrap().state, "idle", "a refusal changes no state");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusal_3_blank_only_transcript_rows_count_as_none() {
    let rig = Rig::new(vec![], false).await;
    rig.meeting(TS_ID, TS_NAME, TS_CREATED, &[("   ", 1.0), ("", 2.0), ("\n\t", 3.0)]).await;
    assert_eq!(draft(&rig.env, TS_ID).await.unwrap_err(), NO_TRANSCRIPT);
    assert!(rig.all_events().is_empty());
    assert_eq!(rig.n_calls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusal_4_no_claude_program() {
    let mut rig = Rig::new(vec![], false).await;
    rig.env.runner = None;
    rig.ts().await;
    assert_eq!(draft(&rig.env, TS_ID).await.unwrap_err(), NO_CLAUDE);
    assert!(rig.all_events().is_empty());
    assert_eq!(get(&rig.env, TS_ID).await.unwrap().state, "idle");
}

// ---------------------------------------------------------------------------
// Draft: what is sent, and what lands
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worked_example_dennis_prompt_and_turn_settings() {
    let rig = Rig::new(vec![text(REPLY)], false).await;
    rig.meeting(DENNIS_ID, DENNIS_TITLE, DENNIS_CREATED, &[("Let's plan the agenda.", 4.0), ("Morning Dennis.", 1.0)]).await;
    rig.rows(DENNIS_ID, &[row("q1", "question", "Who owns the agenda?", "", "")]).await;

    let started = draft(&rig.env, DENNIS_ID).await.unwrap();
    assert_eq!(started.state, "drafting");
    rig.wait_state(DENNIS_ID, "ready", 1).await;

    assert_eq!(rig.n_calls(), 1, "one fresh Claude call per draft");
    let turn = rig.call(0);
    let expected_start = format!(
        "Meeting: {DENNIS_TITLE}\nDate: {}\n\nTRANSCRIPT:\nMorning Dennis.\nLet's plan the agenda.\n\nQ&A LOG:\n\n\nSUGGESTED QUESTIONS STILL OPEN AT THE END:\n- Who owns the agenda?",
        ymd(DENNIS_CREATED)
    );
    assert!(turn.prompt.starts_with(&expected_start), "prompt was:\n{}", turn.prompt);
    assert!(
        turn.prompt.contains("VAULT PROJECTS") && turn.prompt.contains("- mission-control:"),
        "the project picker follows: {}",
        turn.prompt
    );
    assert!(turn.append_system_prompt.as_deref().unwrap().starts_with(note::NOTE_PROMPT));
    assert_eq!(turn.resume, None, "no session resume");
    assert!(!turn.fork, "no fork");
    assert_eq!(turn.model.as_deref(), Some("model-under-test"));
    assert_eq!(turn.effort.as_deref(), Some("effort-under-test"));
    assert_eq!(turn.add_dirs, vec![rig.read_dir.path().to_path_buf()]);
    assert!(turn.cwd.starts_with(rig.work.path()) && turn.cwd != rig.work.path(), "cwd is a folder inside work_root: {:?}", turn.cwd);
    assert!(turn.images.is_empty(), "no pictures");
    for tool in WRITE_TOOLS {
        assert!(!turn.allowed_tools.iter().any(|t| t == tool), "{tool} must not be allowed");
    }
    assert!(!turn.disallowed_tools.iter().any(|t| t == "Read"), "read-only tools stay available");

    // The Dennis name is not an automatic one, so the Title box keeps it.
    let out = get(&rig.env, DENNIS_ID).await.unwrap();
    assert!(out.titles.unwrap().keep_current);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_prompt_header_adds_the_brief_and_the_picker_sees_it_and_past_filings() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    AssistantMetaRepository::set_brief(&rig.pool, TS_ID, "Plan the quarter roadmap").await.unwrap();
    rig.meeting("m-old", "Older sync", "2026-11-01T10:00:00Z", &[]).await;
    AssistantMetaRepository::set_filed(&rig.pool, "m-old", Some("mission-control"), "/v/o.md", "/v/ot.md", "2026-11-02T10:00:00Z").await.unwrap();

    rig.ready(TS_ID).await;
    let prompt = rig.call(0).prompt;
    let date = ymd(TS_CREATED);
    assert!(
        prompt.starts_with(&format!(
            "Meeting: {TS_NAME}\nDate: {date}\n\nBrief:\nPlan the quarter roadmap\n\nTRANSCRIPT:\nGood morning team.\nKick off the storage review.\n\nQ&A LOG:"
        )),
        "prompt was:\n{prompt}"
    );
    assert!(prompt.contains(&format!("THIS MEETING:\n- title: {TS_NAME}\n- brief: Plan the quarter roadmap")), "{prompt}");
    assert!(prompt.contains("MEETINGS JOSEPH FILED BEFORE"), "{prompt}");
    assert!(prompt.contains("\"Older sync\""), "{prompt}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_prompt_has_no_brief_block_when_the_brief_is_empty() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    AssistantMetaRepository::set_brief(&rig.pool, TS_ID, "").await.unwrap();
    rig.ready(TS_ID).await;
    assert!(!rig.call(0).prompt.contains("Brief:\n"), "{}", rig.call(0).prompt);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_prompt_carries_the_q_and_a_log_from_the_rows() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    let mut card = row("c1", "answer", "What is the retention?", "", "");
    card.lead = "Thirty days.".to_string();
    card.phase = "checked".to_string();
    rig.rows(TS_ID, &[card]).await;
    rig.ready(TS_ID).await;
    assert!(rig.call(0).prompt.contains("Q&A LOG:\nQ: What is the retention?\nA: Thirty days."), "{}", rig.call(0).prompt);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn landing_ready_fills_preview_titles_projects_and_the_pick() {
    let rig = Rig::new(vec![text(REPLY)], false).await;
    rig.ts().await;
    rig.rows(TS_ID, &[row("a1", "question", "What is the rollout date?", "March 3.", "call")]).await;

    let started = draft(&rig.env, TS_ID).await.unwrap();
    assert_eq!(started.state, "drafting");
    assert_eq!(rig.count(TS_ID, "drafting"), 1, "the drafting event is sent before draft returns");
    rig.wait_state(TS_ID, "ready", 1).await;

    let out = get(&rig.env, TS_ID).await.unwrap();
    assert_eq!(out.state, "ready");
    assert_eq!(
        out.markdown,
        format!("{BODY}\n\n## Answered questions\n\n- **What is the rollout date?** March 3. (On the call)")
    );
    assert_eq!(out.suggested_project.as_deref(), Some("mission-control"));
    assert_eq!(out.projects, vec!["mission-control".to_string()]);
    assert_eq!(out.error, None);
    let titles = out.titles.clone().expect("titles on a ready note");
    assert_eq!(titles.by_project.get("mission-control"), Some(&format!("Storage Discovery {}", mdy(TS_CREATED))));
    assert_eq!(titles.no_project, format!("Storage Discovery {}", mdy(TS_CREATED)));
    assert_eq!(titles.current, TS_NAME);
    assert!(!titles.keep_current);
    assert_eq!(rig.all_events().last().unwrap(), &out, "the landing event is what get returns");
    assert_eq!(rig.states(TS_ID), vec!["drafting".to_string(), "ready".to_string()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pick_that_is_not_a_vault_project_is_dropped() {
    let reply = "=== SLUG ===\ns\n=== TITLE ===\nTopic\n=== PROJECT ===\nnot-in-the-vault\n=== NOTE ===\n## Summary\n\nBody.";
    let rig = Rig::new(vec![text(reply)], false).await;
    rig.ts().await;
    rig.ready(TS_ID).await;
    let out = get(&rig.env, TS_ID).await.unwrap();
    assert_eq!(out.suggested_project, None);
    assert_eq!(out.projects, vec!["mission-control".to_string()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_reply_and_event_carries_id_title_and_the_live_flag() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    let started = draft(&rig.env, TS_ID).await.unwrap();
    rig.wait_state(TS_ID, "ready", 1).await;
    for out in std::iter::once(started).chain(rig.all_events()) {
        assert_eq!(out.meeting_id, TS_ID);
        assert_eq!(out.meeting_title, TS_NAME);
        assert!(!out.live_meeting);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_event_name_is_the_shared_one() {
    assert_eq!(EVENT, "assistant-meeting-note");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_missing_a_marker_fails_with_the_parse_text() {
    let rig = Rig::new(vec![text(NO_NOTE_MARKER_REPLY)], false).await;
    rig.ts().await;
    draft(&rig.env, TS_ID).await.unwrap();
    rig.wait_state(TS_ID, "failed", 1).await;
    let out = get(&rig.env, TS_ID).await.unwrap();
    assert_eq!(out.state, "failed");
    assert_eq!(out.error.as_deref(), Some("missing === NOTE === marker"));
    assert_eq!(out.markdown, "");
    assert_eq!(out.titles, None);
    assert_eq!(rig.all_events().last().unwrap(), &out);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runner_error_fails_with_its_text() {
    let rig = Rig::new(vec![Reply::Fail("claude exploded: quota-zebra".to_string())], false).await;
    rig.ts().await;
    draft(&rig.env, TS_ID).await.unwrap();
    rig.wait_state(TS_ID, "failed", 1).await;
    let out = get(&rig.env, TS_ID).await.unwrap();
    assert_eq!(out.state, "failed");
    assert!(out.error.unwrap().contains("quota-zebra"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_draft_writes_nothing_to_the_database_the_vault_or_the_meeting_folder() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    let rows = vec![row("q1", "question", "Who signs?", "", "")];
    rig.rows(TS_ID, &rows).await;
    rig.ready(TS_ID).await;
    rig.assert_vault_untouched();
    rig.assert_folder_untouched();
    assert_eq!(AssistantMetaRepository::get(&rig.pool, TS_ID).await.unwrap(), None);
    assert_eq!(AssistantItemsRepository::list_for_meeting(&rig.pool, TS_ID).await.unwrap(), rows);
    assert_eq!(rig.db_title(TS_ID).await, TS_NAME);
}

// ---------------------------------------------------------------------------
// States table
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn table_idle_row_save_errs_and_discard_is_nothing() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    assert_eq!(save(&rig.env, TS_ID, Some("mission-control".into()), None).await.unwrap_err(), NOTHING_TO_SAVE);
    discard(&rig.env, TS_ID, tc("Whatever", true)).await.unwrap();
    assert_eq!(get(&rig.env, TS_ID).await.unwrap().state, "idle");
    assert!(rig.all_events().is_empty());
    assert_eq!(rig.db_title(TS_ID).await, TS_NAME, "an idle discard renames nothing");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn table_drafting_row_get_draft_save() {
    let rig = Rig::new(vec![], true).await;
    rig.ts().await;
    draft(&rig.env, TS_ID).await.unwrap();
    rig.wait_calls(1).await;

    assert_eq!(get(&rig.env, TS_ID).await.unwrap().state, "drafting");
    let again = draft(&rig.env, TS_ID).await.unwrap();
    assert_eq!(again.state, "drafting");
    assert_eq!(save(&rig.env, TS_ID, None, None).await.unwrap_err(), NOTHING_TO_SAVE);
    assert_eq!(get(&rig.env, TS_ID).await.unwrap().state, "drafting", "a refused save leaves it drafting");

    rig.release(5);
    rig.wait_state(TS_ID, "ready", 1).await;
    assert_eq!(rig.n_calls(), 1, "the second Draft press did not call the runner again");
    assert_eq!(rig.count(TS_ID, "drafting"), 1, "and sent no second drafting event");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn table_drafting_row_discard_forgets_it_and_the_landing_is_dropped() {
    let rig = Rig::new(vec![], true).await;
    rig.ts().await;
    draft(&rig.env, TS_ID).await.unwrap();
    rig.wait_calls(1).await;

    discard(&rig.env, TS_ID, tc("Storage Discovery 1/1/26", false)).await.unwrap();
    assert_eq!(get(&rig.env, TS_ID).await.unwrap().state, "idle");
    assert_eq!(rig.states(TS_ID), vec!["drafting".to_string(), "idle".to_string()]);

    rig.release(1);
    rig.finished_then_quiet(1).await;
    assert_eq!(rig.states(TS_ID), vec!["drafting".to_string(), "idle".to_string()], "no event after the idle one");
    assert_eq!(get(&rig.env, TS_ID).await.unwrap().state, "idle");
    assert_eq!(rig.db_title(TS_ID).await, TS_NAME, "no rename");
    rig.assert_vault_untouched();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn table_ready_row_draft_is_ignored_and_returns_ready() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    rig.ready(TS_ID).await;
    let before = get(&rig.env, TS_ID).await.unwrap();
    let again = draft(&rig.env, TS_ID).await.unwrap();
    assert_eq!(again, before);
    assert_eq!(again.state, "ready");
    assert_eq!(rig.n_calls(), 1);
    assert_eq!(rig.states(TS_ID), vec!["drafting".to_string(), "ready".to_string()], "no new event");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn table_failed_row_try_again_drafts_anew() {
    let rig = Rig::new(vec![text(NO_NOTE_MARKER_REPLY), text(SECOND_REPLY)], false).await;
    rig.ts().await;
    draft(&rig.env, TS_ID).await.unwrap();
    rig.wait_state(TS_ID, "failed", 1).await;

    let retry = draft(&rig.env, TS_ID).await.unwrap();
    assert_eq!(retry.state, "drafting");
    assert_eq!(retry.error, None, "the old error is gone");
    rig.wait_state(TS_ID, "ready", 1).await;
    assert_eq!(rig.n_calls(), 2);
    assert!(get(&rig.env, TS_ID).await.unwrap().markdown.starts_with("## Summary\n\nSecond note."));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn table_failed_row_try_again_is_refused_like_a_first_draft() {
    let rig = Rig::new(vec![text(NO_NOTE_MARKER_REPLY)], false).await;
    rig.ts().await;
    draft(&rig.env, TS_ID).await.unwrap();
    rig.wait_state(TS_ID, "failed", 1).await;
    AssistantMetaRepository::set_filed(&rig.pool, TS_ID, None, "/v/n.md", "/v/t.md", "2026-11-26T10:00:00Z").await.unwrap();
    assert_eq!(draft(&rig.env, TS_ID).await.unwrap_err(), ALREADY_FILED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn table_failed_row_save_errs_and_discard_forgets_it() {
    let rig = Rig::new(vec![text(NO_NOTE_MARKER_REPLY)], false).await;
    rig.ts().await;
    draft(&rig.env, TS_ID).await.unwrap();
    rig.wait_state(TS_ID, "failed", 1).await;
    assert_eq!(save(&rig.env, TS_ID, None, None).await.unwrap_err(), NOTHING_TO_SAVE);
    assert_eq!(get(&rig.env, TS_ID).await.unwrap().state, "failed");

    discard(&rig.env, TS_ID, tc("Storage Discovery 1/1/26", false)).await.unwrap();
    assert_eq!(get(&rig.env, TS_ID).await.unwrap().state, "idle");
    assert_eq!(rig.all_events().last().unwrap().state, "idle");
    assert_eq!(rig.db_title(TS_ID).await, TS_NAME, "only a ready draft renames on Discard");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn table_ready_row_discard_applies_the_suggested_title_and_forgets_the_draft() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    rig.ready(TS_ID).await;
    let suggested = format!("Storage Discovery {}", mdy(TS_CREATED));

    discard(&rig.env, TS_ID, tc(&suggested, false)).await.unwrap();

    assert_eq!(rig.db_title(TS_ID).await, suggested);
    let out = get(&rig.env, TS_ID).await.unwrap();
    assert_eq!(out.state, "idle");
    assert_eq!(out.meeting_title, suggested);
    let last = rig.all_events().last().unwrap().clone();
    assert_eq!(last.state, "idle");
    assert_eq!(last.markdown, "");
    assert_eq!(AssistantMetaRepository::get(&rig.pool, TS_ID).await.unwrap(), None, "the meta row is never touched");
    rig.assert_vault_untouched();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discard_with_an_edited_title_renames_to_it() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    rig.ready(TS_ID).await;
    discard(&rig.env, TS_ID, tc("PNC - Joseph's own name 11/25/26", true)).await.unwrap();
    assert_eq!(rig.db_title(TS_ID).await, "PNC - Joseph's own name 11/25/26");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discard_leaves_a_sidebar_rename_alone_for_an_unedited_suggestion() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    rig.ready(TS_ID).await;
    sqlx::query("UPDATE meetings SET title = 'Joseph renamed it' WHERE id = ?").bind(TS_ID).execute(&rig.pool).await.unwrap();
    discard(&rig.env, TS_ID, tc(&format!("Storage Discovery {}", mdy(TS_CREATED)), false)).await.unwrap();
    assert_eq!(rig.db_title(TS_ID).await, "Joseph renamed it");
    assert_eq!(get(&rig.env, TS_ID).await.unwrap().state, "idle");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discard_with_no_title_choice_renames_nothing() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    rig.ready(TS_ID).await;
    discard(&rig.env, TS_ID, None).await.unwrap();
    assert_eq!(rig.db_title(TS_ID).await, TS_NAME);
    assert_eq!(get(&rig.env, TS_ID).await.unwrap().state, "idle");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_a_discard_a_new_draft_is_allowed() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    rig.ready(TS_ID).await;
    discard(&rig.env, TS_ID, None).await.unwrap();
    rig.ready(TS_ID).await;
    assert_eq!(rig.n_calls(), 2);
}

// ---------------------------------------------------------------------------
// Save
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn save_1_a_bad_project_is_refused_and_the_draft_stays_ready() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    rig.ready(TS_ID).await;
    let events_before = rig.all_events().len();

    let err = save(&rig.env, TS_ID, Some("no-such-project".to_string()), tc("Whatever", true)).await.unwrap_err();
    assert_eq!(err, "\"no-such-project\" is not a project in the vault");
    assert_eq!(get(&rig.env, TS_ID).await.unwrap().state, "ready");
    assert_eq!(rig.all_events().len(), events_before, "no event");
    assert_eq!(rig.db_title(TS_ID).await, TS_NAME);
    rig.assert_vault_untouched();
    assert_eq!(AssistantMetaRepository::get(&rig.pool, TS_ID).await.unwrap(), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn save_1_the_project_check_comes_before_the_filed_race_check() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    rig.ready(TS_ID).await;
    AssistantMetaRepository::set_filed(&rig.pool, TS_ID, None, "/v/n.md", "/v/t.md", "2026-11-26T10:00:00Z").await.unwrap();
    let err = save(&rig.env, TS_ID, Some("no-such-project".to_string()), None).await.unwrap_err();
    assert_eq!(err, "\"no-such-project\" is not a project in the vault");
    assert_eq!(rig.count(TS_ID, "filed"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn save_2_a_meeting_filed_since_the_draft_becomes_filed_and_nothing_is_written() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    rig.ready(TS_ID).await;
    // The live bar (another path) files the meeting between the draft and the Save.
    AssistantMetaRepository::set_filed(&rig.pool, TS_ID, Some("mission-control"), "/v/live.md", "/v/live_t.md", "2026-11-26T11:00:00Z")
        .await
        .unwrap();

    let err = save(&rig.env, TS_ID, Some("mission-control".to_string()), tc(&format!("Storage Discovery {}", mdy(TS_CREATED)), false))
        .await
        .unwrap_err();
    assert_eq!(err, ALREADY_FILED);

    let out = get(&rig.env, TS_ID).await.unwrap();
    assert_eq!(out.state, "filed");
    assert_eq!(out.filed.unwrap().note_path, "/v/live.md");
    assert_eq!(rig.all_events().last().unwrap().state, "filed", "an event was sent");
    rig.assert_vault_untouched();
    assert_eq!(rig.db_title(TS_ID).await, TS_NAME, "no rename");
    let meta = AssistantMetaRepository::get(&rig.pool, TS_ID).await.unwrap().unwrap();
    assert_eq!(meta.vault_note_path.as_deref(), Some("/v/live.md"), "the other filing is untouched");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn save_3_a_filing_failure_fails_the_note_with_the_text_and_keeps_the_name() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    rig.ready(TS_ID).await;
    // Break filing after the project check passes: _sources/meetings is a file.
    std::fs::create_dir_all(rig.vault.path().join("_sources")).unwrap();
    std::fs::write(rig.vault.path().join("_sources/meetings"), "in the way").unwrap();

    let err = save(
        &rig.env,
        TS_ID,
        Some("mission-control".to_string()),
        tc(&format!("Storage Discovery {}", mdy(TS_CREATED)), false),
    )
    .await
    .unwrap_err();
    assert!(!err.is_empty());

    let out = get(&rig.env, TS_ID).await.unwrap();
    assert_eq!(out.state, "failed");
    assert_eq!(out.error.as_deref(), Some(err.as_str()));
    let last = rig.all_events().last().unwrap().clone();
    assert_eq!((last.state.as_str(), last.error.as_deref()), ("failed", Some(err.as_str())));
    assert_eq!(rig.db_title(TS_ID).await, TS_NAME, "name unchanged");
    assert_eq!(AssistantMetaRepository::get(&rig.pool, TS_ID).await.unwrap(), None, "not recorded as filed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn save_4_success_files_the_note_dated_with_the_meeting_and_records_it() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    rig.ready(TS_ID).await;
    let when = ymd(TS_CREATED);
    assert_ne!(when, Local::now().format("%Y-%m-%d").to_string(), "fixture date must differ from today");
    let title = format!("Storage Discovery {}", mdy(TS_CREATED));

    let saved = save(&rig.env, TS_ID, Some("mission-control".to_string()), tc(&title, false)).await.expect("save");

    assert_eq!(saved.project.as_deref(), Some("mission-control"));
    assert!(saved.note_path.ends_with(&format!("_sources/meetings/{when}-test-mac-canned-note.md")), "{}", saved.note_path);
    assert!(saved.note_path.starts_with(rig.vault.path().to_str().unwrap()), "filed inside the temp vault: {}", saved.note_path);
    let note = std::fs::read_to_string(&saved.note_path).unwrap();
    assert_eq!(note.lines().next(), Some(format!("# {title}").as_str()), "{note}");
    assert!(note.contains(&format!("- Date: {when}")), "dated with the meeting's date: {note}");
    assert!(note.contains("Canned note."), "{note}");
    let transcript = std::fs::read_to_string(saved.note_path.replace(".md", "_transcript.md")).unwrap();
    assert!(transcript.contains("Good morning team.") && transcript.contains("Kick off the storage review."), "{transcript}");
    let page = std::fs::read_to_string(rig.vault.path().join("wiki/Projects/mission-control.md")).unwrap();
    assert!(page.contains("## Meetings") && page.contains(&format!("[[{when}-test-mac-canned-note]]")), "{page}");
    assert_eq!(git_out(rig.vault.path(), &["rev-list", "--count", "HEAD"]), "2", "one commit for the filing");

    assert_eq!(rig.db_title(TS_ID).await, title, "renamed per the Title choice");
    let meta = AssistantMetaRepository::get(&rig.pool, TS_ID).await.unwrap().unwrap();
    assert_eq!(meta.vault_project.as_deref(), Some("mission-control"));
    assert_eq!(meta.vault_note_path.as_deref(), Some(saved.note_path.as_str()));
    assert!(meta.filed_at.is_some());

    let out = get(&rig.env, TS_ID).await.unwrap();
    assert_eq!(out.state, "saved");
    assert_eq!(out.saved_project.as_deref(), Some("mission-control"));
    assert_eq!(out.meeting_title, title);
    assert_eq!(rig.all_events().last().unwrap(), &out, "the saved event");
}

fn head_files(dir: &std::path::Path) -> Vec<String> {
    let mut v: Vec<String> = git_out(dir, &["show", "--name-only", "--pretty=format:", "HEAD"])
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    v.sort();
    v
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn save_4_a_project_filing_commits_the_lowercase_wiki_page_with_the_note_and_transcript() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    rig.ready(TS_ID).await;
    let names: Vec<String> = std::fs::read_dir(rig.vault.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert!(names.iter().any(|n| n == "wiki") && !names.iter().any(|n| n == "Wiki"), "fixture folder is lowercase: {names:?}");

    let when = ymd(TS_CREATED);
    let title = format!("Storage Discovery {}", mdy(TS_CREATED));
    let res = save(&rig.env, TS_ID, Some("mission-control".to_string()), tc(&title, false)).await;
    let saved = res.expect("save must succeed in a lowercase wiki vault");

    let mut want = vec![
        format!("_sources/meetings/{when}-test-mac-canned-note.md"),
        format!("_sources/meetings/{when}-test-mac-canned-note_transcript.md"),
        "wiki/Projects/mission-control.md".to_string(),
    ];
    want.sort();
    assert_eq!(head_files(rig.vault.path()), want);
    let page = std::fs::read_to_string(rig.vault.path().join("wiki/Projects/mission-control.md")).unwrap();
    assert!(page.contains("## Meetings"), "{page}");
    assert!(std::path::Path::new(&saved.note_path).exists());
    assert_eq!(git_out(rig.vault.path(), &["status", "--porcelain"]), "", "nothing left uncommitted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn save_4_no_project_commits_only_the_note_and_transcript() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    rig.ready(TS_ID).await;
    let when = ymd(TS_CREATED);
    save(&rig.env, TS_ID, None, tc(&format!("Storage Discovery {}", mdy(TS_CREATED)), false)).await.expect("save");
    let mut want = vec![
        format!("_sources/meetings/{when}-test-mac-canned-note.md"),
        format!("_sources/meetings/{when}-test-mac-canned-note_transcript.md"),
    ];
    want.sort();
    assert_eq!(head_files(rig.vault.path()), want);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn save_4_an_edited_title_heads_the_note_and_renames() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    rig.ready(TS_ID).await;
    let saved = save(&rig.env, TS_ID, Some("mission-control".to_string()), tc("PNC - My Own Title 11/25/26", true)).await.unwrap();
    assert_eq!(rig.db_title(TS_ID).await, "PNC - My Own Title 11/25/26");
    let note = std::fs::read_to_string(&saved.note_path).unwrap();
    assert_eq!(note.lines().next(), Some("# PNC - My Own Title 11/25/26"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn save_4_no_project_files_the_note_with_no_page_link() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    rig.ready(TS_ID).await;
    let saved = save(&rig.env, TS_ID, None, tc(&format!("Storage Discovery {}", mdy(TS_CREATED)), false)).await.unwrap();
    assert_eq!(saved.project, None);
    assert!(std::path::Path::new(&saved.note_path).exists());
    assert_eq!(std::fs::read_to_string(rig.vault.path().join("wiki/Projects/mission-control.md")).unwrap(), "# MC\n");
    let out = get(&rig.env, TS_ID).await.unwrap();
    assert_eq!((out.state.as_str(), out.saved_project), ("saved", None));
    let meta = AssistantMetaRepository::get(&rig.pool, TS_ID).await.unwrap().unwrap();
    assert_eq!(meta.vault_project, None);
    assert!(meta.filed_at.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn save_4_after_an_app_restart_the_saved_meeting_shows_filed() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    rig.ready(TS_ID).await;
    let saved = save(&rig.env, TS_ID, Some("mission-control".to_string()), None).await.unwrap();
    let filed_at = AssistantMetaRepository::get(&rig.pool, TS_ID).await.unwrap().unwrap().filed_at.unwrap();

    let mut restarted = rig.env.clone();
    restarted.notes = new_handle();
    let out = get(&restarted, TS_ID).await.unwrap();
    assert_eq!(out.state, "filed");
    assert_eq!(out.filed, Some(FiledOut { project: Some("mission-control".to_string()), note_path: saved.note_path.clone(), filed_at }));
    assert_eq!(draft(&restarted, TS_ID).await.unwrap_err(), ALREADY_FILED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn save_5_dry_run_files_nothing_and_records_nothing() {
    let mut rig = Rig::new(vec![], false).await;
    rig.env.dry_run = true;
    rig.ts().await;
    rig.ready(TS_ID).await;

    let saved = save(&rig.env, TS_ID, Some("mission-control".to_string()), None).await.expect("a dry run still succeeds");
    assert_eq!(saved.project.as_deref(), Some("mission-control"));
    rig.assert_vault_untouched();
    assert_eq!(AssistantMetaRepository::get(&rig.pool, TS_ID).await.unwrap(), None, "no filing recorded");
    let out = get(&rig.env, TS_ID).await.unwrap();
    assert_eq!(out.state, "saved");
    assert_eq!(out.saved_project.as_deref(), Some("mission-control"));
    assert_eq!(rig.all_events().last().unwrap().state, "saved");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn table_saved_row_draft_is_ignored_save_errs_discard_is_nothing() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    rig.ready(TS_ID).await;
    save(&rig.env, TS_ID, Some("mission-control".to_string()), None).await.unwrap();
    let events = rig.all_events().len();
    let title_now = rig.db_title(TS_ID).await;

    let again = draft(&rig.env, TS_ID).await.unwrap();
    assert_eq!(again.state, "saved");
    assert_eq!(save(&rig.env, TS_ID, None, None).await.unwrap_err(), NOTHING_TO_SAVE);
    discard(&rig.env, TS_ID, tc("Another name", true)).await.unwrap();

    assert_eq!(get(&rig.env, TS_ID).await.unwrap().state, "saved");
    assert_eq!(rig.n_calls(), 1);
    assert_eq!(rig.all_events().len(), events, "no event for any of the three");
    assert_eq!(rig.db_title(TS_ID).await, title_now, "no rename");
}

// ---------------------------------------------------------------------------
// items_deleted
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn items_deleted_while_drafting_drafts_again_from_the_rows_left_and_the_second_reply_wins() {
    let rig = Rig::new(vec![text(REPLY), text(SECOND_REPLY)], true).await;
    rig.ts().await;
    rig.rows(TS_ID, &[row("q1", "question", "Who signs the order?", "", "")]).await;
    draft(&rig.env, TS_ID).await.unwrap();
    rig.wait_calls(1).await;
    assert!(rig.call(0).prompt.contains("Who signs the order?"));

    rig.rows(TS_ID, &[]).await;
    items_deleted(&rig.env, TS_ID).await;

    rig.release(1);
    rig.wait_calls(2).await;
    assert_eq!(get(&rig.env, TS_ID).await.unwrap().state, "drafting", "stays drafting until the second run lands");
    assert_eq!(rig.count(TS_ID, "ready"), 0, "the first reply never shows");
    assert!(!rig.call(1).prompt.contains("Who signs the order?"), "the second run uses the rows left: {}", rig.call(1).prompt);

    rig.release(1);
    rig.wait_state(TS_ID, "ready", 1).await;
    assert_eq!(rig.n_calls(), 2);
    let out = get(&rig.env, TS_ID).await.unwrap();
    assert!(out.markdown.starts_with("## Summary\n\nSecond note."), "{}", out.markdown);
    assert_eq!(rig.count(TS_ID, "ready"), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn items_deleted_while_ready_goes_back_to_drafting_with_an_event_and_runs_again() {
    let rig = Rig::new(vec![text(REPLY), text(SECOND_REPLY)], true).await;
    rig.ts().await;
    rig.rows(TS_ID, &[row("q1", "question", "Who signs the order?", "", "")]).await;
    rig.release(1);
    rig.ready(TS_ID).await;

    rig.rows(TS_ID, &[]).await;
    items_deleted(&rig.env, TS_ID).await;

    assert_eq!(get(&rig.env, TS_ID).await.unwrap().state, "drafting", "back to drafting now");
    assert_eq!(rig.all_events().last().unwrap().state, "drafting", "with an event");
    assert_eq!(rig.count(TS_ID, "drafting"), 2);
    rig.wait_calls(2).await;
    assert!(!rig.call(1).prompt.contains("Who signs the order?"), "{}", rig.call(1).prompt);

    rig.release(1);
    rig.wait_state(TS_ID, "ready", 2).await;
    assert!(get(&rig.env, TS_ID).await.unwrap().markdown.starts_with("## Summary\n\nSecond note."));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn items_deleted_leaves_idle_failed_saved_and_filed_alone() {
    // idle
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    items_deleted(&rig.env, TS_ID).await;
    assert_eq!((get(&rig.env, TS_ID).await.unwrap().state, rig.n_calls(), rig.all_events().len()), ("idle".to_string(), 0, 0));

    // failed
    let rig = Rig::new(vec![text(NO_NOTE_MARKER_REPLY)], false).await;
    rig.ts().await;
    draft(&rig.env, TS_ID).await.unwrap();
    rig.wait_state(TS_ID, "failed", 1).await;
    let events = rig.all_events().len();
    items_deleted(&rig.env, TS_ID).await;
    assert_eq!(get(&rig.env, TS_ID).await.unwrap().state, "failed");
    assert_eq!((rig.n_calls(), rig.all_events().len()), (1, events));

    // saved
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    rig.ready(TS_ID).await;
    save(&rig.env, TS_ID, None, None).await.unwrap();
    let events = rig.all_events().len();
    items_deleted(&rig.env, TS_ID).await;
    assert_eq!(get(&rig.env, TS_ID).await.unwrap().state, "saved");
    assert_eq!((rig.n_calls(), rig.all_events().len()), (1, events));

    // filed
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    AssistantMetaRepository::set_filed(&rig.pool, TS_ID, None, "/v/n.md", "/v/t.md", "2026-11-26T10:00:00Z").await.unwrap();
    items_deleted(&rig.env, TS_ID).await;
    assert_eq!(get(&rig.env, TS_ID).await.unwrap().state, "filed");
    assert_eq!((rig.n_calls(), rig.all_events().len()), (0, 0));
}

// ---------------------------------------------------------------------------
// Missed cases
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_stop_the_live_meeting_is_flagged_and_a_page_draft_leaves_the_live_history_alone() {
    let rig = Rig::new(vec![], false).await;
    rig.ts().await;
    rig.meeting("m-other", "Some other call", "2026-11-20T10:00:00Z", &[("Hello there.", 1.0)]).await;
    // Stop: the live collector is reset, then its meeting is saved.
    rig.history.lock().unwrap().reset(0);
    history::save_for_meeting(&rig.pool, &rig.history, TS_ID).await.unwrap();

    let snapshot = |h: &HistoryHandle| {
        let c = h.lock().unwrap();
        (c.saved_meeting_id(), c.brief().to_string(), c.is_empty(), c.delete_generation(), c.opened_ms())
    };
    let before = snapshot(&rig.history);
    assert_eq!(before.0.as_deref(), Some(TS_ID));

    assert!(get(&rig.env, TS_ID).await.unwrap().live_meeting, "liveMeeting is true for the call that just ended");
    assert!(!get(&rig.env, "m-other").await.unwrap().live_meeting);

    rig.ready(TS_ID).await;
    assert!(rig.all_events().iter().all(|e| e.live_meeting), "every event of that meeting says so");
    assert_eq!(get(&rig.env, TS_ID).await.unwrap().state, "ready");
    assert_eq!(snapshot(&rig.history), before, "the live history is unchanged");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_draft_click_while_drafting_calls_the_runner_once() {
    let rig = Rig::new(vec![], true).await;
    rig.ts().await;
    draft(&rig.env, TS_ID).await.unwrap();
    rig.wait_calls(1).await;
    let second = draft(&rig.env, TS_ID).await.unwrap();
    assert_eq!(second.state, "drafting");
    rig.release(10);
    rig.wait_state(TS_ID, "ready", 1).await;
    rig.finished_then_quiet(1).await;
    assert_eq!(rig.n_calls(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_meeting_row_deleted_mid_draft_drops_the_landing() {
    let rig = Rig::new(vec![], true).await;
    rig.ts().await;
    draft(&rig.env, TS_ID).await.unwrap();
    rig.wait_calls(1).await;
    sqlx::query("DELETE FROM meetings WHERE id = ?").bind(TS_ID).execute(&rig.pool).await.unwrap();

    rig.release(1);
    rig.finished_then_quiet(1).await;

    assert_eq!(rig.states(TS_ID), vec!["drafting".to_string()], "no event from the landing");
    rig.assert_vault_untouched();
    assert_eq!(get(&rig.env, TS_ID).await.unwrap_err(), NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_belongs_to_its_own_draft_so_an_old_landing_never_fills_a_newer_one() {
    let rig = Rig::new(vec![text(REPLY), text(SECOND_REPLY)], true).await;
    rig.ts().await;
    draft(&rig.env, TS_ID).await.unwrap();
    rig.wait_calls(1).await;
    discard(&rig.env, TS_ID, None).await.unwrap();
    draft(&rig.env, TS_ID).await.unwrap();
    rig.wait_calls(2).await;

    // The permits go to the waiting calls in the order they began: the first
    // (discarded) run lands first.
    rig.release(1);
    rig.finished_then_quiet(1).await;
    assert_eq!(get(&rig.env, TS_ID).await.unwrap().state, "drafting", "the old run did not settle the new draft");
    assert_eq!(rig.count(TS_ID, "ready"), 0);

    rig.release(1);
    rig.wait_state(TS_ID, "ready", 1).await;
    assert!(get(&rig.env, TS_ID).await.unwrap().markdown.starts_with("## Summary\n\nSecond note."));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_meetings_have_separate_page_notes() {
    let rig = Rig::new(vec![text(REPLY), text(SECOND_REPLY)], false).await;
    rig.ts().await;
    rig.meeting("m-two", "Meeting 25_11_27_09_00_00", "2026-11-26T09:00:00Z", &[("Another call line.", 1.0)]).await;
    rig.ready(TS_ID).await;
    assert_eq!(get(&rig.env, "m-two").await.unwrap().state, "idle");

    rig.ready("m-two").await;
    discard(&rig.env, TS_ID, None).await.unwrap();
    assert_eq!(get(&rig.env, TS_ID).await.unwrap().state, "idle");
    assert_eq!(get(&rig.env, "m-two").await.unwrap().state, "ready", "discarding one leaves the other");
    assert!(rig.call(1).prompt.contains("Another call line."));
    assert!(!rig.call(1).prompt.contains("Good morning team."));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quitting_mid_draft_leaves_nothing_written_and_a_fresh_handle_shows_idle() {
    let rig = Rig::new(vec![], true).await;
    rig.ts().await;
    draft(&rig.env, TS_ID).await.unwrap();
    rig.wait_calls(1).await;

    // The app quits: the handle goes away, a new one starts empty.
    let mut fresh = rig.env.clone();
    fresh.notes = new_handle();
    assert_eq!(get(&fresh, TS_ID).await.unwrap().state, "idle");

    rig.release(1);
    rig.finished_then_quiet(1).await;
    rig.assert_vault_untouched();
    rig.assert_folder_untouched();
    assert_eq!(AssistantMetaRepository::get(&rig.pool, TS_ID).await.unwrap(), None);
    assert_eq!(rig.db_title(TS_ID).await, TS_NAME);
    assert_eq!(get(&fresh, TS_ID).await.unwrap().state, "idle");
}
