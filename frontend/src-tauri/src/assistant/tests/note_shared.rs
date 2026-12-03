// Locked tests for the shared note pieces (slice S1).
//
// Entry points under test: note::{compose_draft_input, open_from_rows},
// history::saved_transcript, lanes::fresh_note_turn, and core's
// meeting_facts_by_id, file_note and apply_title_choice.
// Temp dirs and an in-memory database only; never the real Meetily database
// or the real vault.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex as StdMutex};

use sqlx::SqlitePool;

use super::tests::git_vault;
use super::{apply_title_choice, file_note, meeting_facts_by_id, FileNoteInput, MeetingFacts, TitleChoice};
use crate::assistant::ask_list::{AnswerHow, AnsweredItem};
use crate::assistant::claude_cli::{ClaudeOutcome, ClaudeTurn, READ_ONLY_TOOLS, WRITE_TOOLS};
use crate::assistant::lanes::{fresh_note_turn, FreshNote, Runner};
use crate::assistant::meeting_title::TitleSuggestions;
use crate::assistant::note::{self, NoteDraft};
use crate::database::repositories::assistant_items::tests::{add_meeting_at, test_pool};
use crate::database::repositories::assistant_items::{AssistantItem, AssistantItemsRepository};
use crate::database::repositories::assistant_meta::AssistantMetaRepository;

const STARTED: &str = "2026-12-02T15:00:00Z";

fn row(id: &str, kind: &str, question: &str, answer: &str) -> AssistantItem {
    AssistantItem {
        id: id.into(),
        kind: kind.into(),
        call_time: 1.0,
        shown_at: "2026-12-02T15:00:01Z".into(),
        question: question.into(),
        lead: String::new(),
        bullets: vec![],
        why: String::new(),
        source: String::new(),
        phase: "checked".into(),
        changed_lines: vec![],
        answer: answer.into(),
        answered_how: String::new(),
        answered_call_time: None,
        owner: String::new(),
        owner_name: String::new(),
        due: String::new(),
    }
}

fn answered(question: &str, answer: &str) -> AnsweredItem {
    AnsweredItem { id: "a1".into(), question: question.into(), answer: answer.into(), how: AnswerHow::Call, at: 0 }
}

// ---------------------------------------------------------------------
// compose_draft_input
// ---------------------------------------------------------------------

#[test]
fn startup_context_reads_and_names_the_brain_vault_wiki_paths_never_the_old_root() {
    let home = tempfile::tempdir().unwrap();
    let wiki = home.path().join("brain/vault/wiki");
    std::fs::create_dir_all(wiki.join("Projects")).unwrap();
    std::fs::write(wiki.join("index.md"), "- [[Projects/fesco]] FESCO\n").unwrap();
    std::fs::write(wiki.join("Projects/fesco.md"), "FESCO PAGE TEXT\n").unwrap();

    let startup = crate::assistant::startup_context::Startup::load(home.path());
    let (text, slug) = startup.render("FESCO discovery call");

    assert_eq!(slug.as_deref(), Some("fesco"));
    assert!(text.contains("FESCO PAGE TEXT"), "{text}");
    assert!(text.contains("brain/vault/wiki/index.md"), "{text}");
    assert!(text.contains("brain/vault/wiki/Projects/fesco.md"), "{text}");
    assert!(!text.contains("brain/wiki/"), "{text}");
}

#[test]
fn resolve_vault_root_blank_or_spaces_gives_the_default_brain_vault_folder() {
    let default = dirs::home_dir().unwrap().join("brain").join("vault");
    assert_eq!(super::resolve_vault_root(""), default);
    assert_eq!(super::resolve_vault_root("   "), default);
    assert_eq!(super::resolve_vault_root(" \t\n "), default);
}

#[test]
fn resolve_vault_root_keeps_a_set_path_unchanged() {
    assert_eq!(super::resolve_vault_root("/x/y"), std::path::PathBuf::from("/x/y"));
}

#[test]
fn compose_example_a_qa_log_answered_and_open_no_picker() {
    let got = note::compose_draft_input(
        "Q: What are your fees?\nA: Ten percent of rent.",
        &[answered("What is the timeline?", "Q1.")],
        &["Who owns DNS?".to_string()],
        "",
    );
    assert_eq!(
        got,
        "Q: What are your fees?\nA: Ten percent of rent.\n\nQUESTIONS ANSWERED DURING THE CALL:\n- What is the timeline? Answer: Q1.\n\nSUGGESTED QUESTIONS STILL OPEN AT THE END:\n- Who owns DNS?"
    );
}

#[test]
fn compose_example_b_keeps_the_leading_blank_pair_when_only_open_and_picker() {
    let got = note::compose_draft_input("", &[], &["Who owns DNS?".to_string()], "PROJECTS:\n- mission-control");
    assert_eq!(got, "\n\nSUGGESTED QUESTIONS STILL OPEN AT THE END:\n- Who owns DNS?\n\nPROJECTS:\n- mission-control");
}

#[test]
fn compose_example_c_all_empty_is_empty() {
    assert_eq!(note::compose_draft_input("", &[], &[], ""), "");
}

#[test]
fn compose_joins_many_lines_and_orders_all_four_blocks() {
    let got = note::compose_draft_input(
        "Q: Who signs?\nA: Dana.",
        &[answered("When is go-live?", "March."), answered("Which region?", "East.")],
        &["Is there a freeze?".to_string(), "Who pays for the pilot?".to_string()],
        "PICK:\n- alpha",
    );
    assert_eq!(
        got,
        "Q: Who signs?\nA: Dana.\n\nQUESTIONS ANSWERED DURING THE CALL:\n- When is go-live? Answer: March.\n- Which region? Answer: East.\n\nSUGGESTED QUESTIONS STILL OPEN AT THE END:\n- Is there a freeze?\n- Who pays for the pilot?\n\nPICK:\n- alpha"
    );
}

// ---------------------------------------------------------------------
// open_from_rows
// ---------------------------------------------------------------------

#[test]
fn open_from_rows_mixed_kinds_and_blank_answers() {
    let rows = vec![
        row("r1", "question", "Who owns the agenda for the next customer meeting?", ""),
        row("r2", "question", "Is the workshop still Thursday?", "Yes, Thursday 2pm."),
        row("r3", "for_you", "Can you send the deck?", "  "),
        row("r4", "todo", "Send Dennis the deck", ""),
    ];
    assert_eq!(
        note::open_from_rows(&rows),
        vec!["Who owns the agenda for the next customer meeting?".to_string(), "Can you send the deck?".to_string()]
    );
}

#[test]
fn open_from_rows_never_lists_answer_ask_or_todo_kinds_and_keeps_row_order() {
    let rows = vec![
        row("r1", "for_you", "Zeta question?", ""),
        row("r2", "answer", "A card question?", ""),
        row("r3", "ask", "An ask question?", ""),
        row("r4", "todo", "A todo text", ""),
        row("r5", "question", "Alpha question?", "\n"),
    ];
    assert_eq!(note::open_from_rows(&rows), vec!["Zeta question?".to_string(), "Alpha question?".to_string()]);
    assert!(note::open_from_rows(&[]).is_empty());
}

// ---------------------------------------------------------------------
// saved_transcript
// ---------------------------------------------------------------------

async fn transcripts_pool() -> SqlitePool {
    let pool = test_pool().await;
    sqlx::query("CREATE TABLE transcripts (id TEXT PRIMARY KEY, meeting_id TEXT NOT NULL, transcript TEXT NOT NULL, timestamp TEXT NOT NULL, audio_start_time REAL)")
        .execute(&pool)
        .await
        .unwrap();
    pool
}

async fn add_line(pool: &SqlitePool, id: &str, meeting: &str, text: &str, start: Option<f64>, ts: &str) {
    sqlx::query("INSERT INTO transcripts (id, meeting_id, transcript, timestamp, audio_start_time) VALUES (?, ?, ?, ?, ?)")
        .bind(id)
        .bind(meeting)
        .bind(text)
        .bind(ts)
        .bind(start)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn saved_transcript_orders_by_audio_start_nulls_last_and_skips_other_meetings() {
    let pool = transcripts_pool().await;
    add_meeting_at(&pool, "m1", "One", None, STARTED).await;
    add_meeting_at(&pool, "m2", "Two", None, STARTED).await;
    add_line(&pool, "t1", "m1", "second", Some(12.5), "10:00:09").await;
    add_line(&pool, "t2", "m1", "first", Some(3.0), "10:00:20").await;
    add_line(&pool, "t3", "m1", "late", None, "10:00:01").await;
    add_line(&pool, "t4", "m1", "third", Some(40.0), "10:00:05").await;
    add_line(&pool, "t5", "m2", "other meeting", Some(1.0), "10:00:00").await;
    assert_eq!(
        crate::assistant::history::saved_transcript(&pool, "m1").await,
        Ok("first\nsecond\nthird\nlate".to_string())
    );
}

#[tokio::test]
async fn saved_transcript_breaks_ties_by_timestamp_including_among_null_rows() {
    let pool = transcripts_pool().await;
    add_meeting_at(&pool, "m1", "One", None, STARTED).await;
    add_line(&pool, "t1", "m1", "tie-b", Some(5.0), "10:00:30").await;
    add_line(&pool, "t2", "m1", "tie-a", Some(5.0), "10:00:02").await;
    add_line(&pool, "t3", "m1", "null-b", None, "10:00:08").await;
    add_line(&pool, "t4", "m1", "null-a", None, "10:00:03").await;
    assert_eq!(
        crate::assistant::history::saved_transcript(&pool, "m1").await,
        Ok("tie-a\ntie-b\nnull-a\nnull-b".to_string())
    );
}

#[tokio::test]
async fn saved_transcript_with_no_rows_is_ok_empty() {
    let pool = transcripts_pool().await;
    add_meeting_at(&pool, "m1", "One", None, STARTED).await;
    add_meeting_at(&pool, "m2", "Two", None, STARTED).await;
    add_line(&pool, "t1", "m2", "only m2", Some(1.0), "10:00:00").await;
    assert_eq!(crate::assistant::history::saved_transcript(&pool, "m1").await, Ok(String::new()));
    assert_eq!(crate::assistant::history::saved_transcript(&pool, "nope").await, Ok(String::new()));
}

// ---------------------------------------------------------------------
// fresh_note_turn
// ---------------------------------------------------------------------

fn recording_runner(text: &str, error: Option<&str>) -> (Runner, Arc<StdMutex<Vec<ClaudeTurn>>>) {
    let calls = Arc::new(StdMutex::new(Vec::new()));
    let seen = calls.clone();
    let (text, error) = (text.to_string(), error.map(str::to_string));
    let runner: Runner = Arc::new(move |turn, _on_delta, _register| {
        seen.lock().unwrap().push(turn);
        let outcome = ClaudeOutcome { session_id: Some("sess-x".into()), text: text.clone(), error: error.clone() };
        Box::pin(async move { outcome })
    });
    (runner, calls)
}

fn fresh_call() -> FreshNote {
    FreshNote {
        cwd: std::env::temp_dir().join("fresh-note-cwd-test"),
        model: "opus-test".into(),
        effort: "high-test".into(),
        read_dirs: vec![std::env::temp_dir().join("read-a"), std::env::temp_dir().join("read-b")],
        system_prompt: "WRITE THE NOTE".into(),
        prompt: "TRANSCRIPT:\nhello".into(),
    }
}

#[tokio::test]
async fn fresh_note_turn_sends_one_fresh_read_only_turn_and_returns_the_text() {
    let (runner, calls) = recording_runner("=== SLUG ===\nx", None);
    let call = fresh_call();
    let got = fresh_note_turn(&runner, call.clone()).await;
    assert_eq!(got, Ok("=== SLUG ===\nx".to_string()));

    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1, "the runner is called exactly once");
    let t = &calls[0];
    assert_eq!(t.prompt, call.prompt);
    assert_eq!(t.cwd, call.cwd);
    assert_eq!(t.model.as_deref(), Some("opus-test"));
    assert_eq!(t.effort.as_deref(), Some("high-test"));
    assert_eq!(t.append_system_prompt.as_deref(), Some("WRITE THE NOTE"));
    assert_eq!(t.resume, None, "no session resume");
    assert!(!t.fork, "no fork");
    assert!(t.safe_mode);
    assert_eq!(t.add_dirs, call.read_dirs);
    assert_eq!(t.allowed_tools, READ_ONLY_TOOLS.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    assert_eq!(t.disallowed_tools, WRITE_TOOLS.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    assert!(t.images.is_empty(), "no pictures");
    assert!(t.image_labels.is_empty());
}

#[tokio::test]
async fn fresh_note_turn_error_outcome_is_err_with_the_outcome_text() {
    let (runner, calls) = recording_runner("streamed before it broke", Some("claude exited with code 7"));
    let got = fresh_note_turn(&runner, fresh_call()).await;
    assert_eq!(got, Err("claude exited with code 7".to_string()));
    assert_eq!(calls.lock().unwrap().len(), 1);
}

// ---------------------------------------------------------------------
// meeting_facts_by_id
// ---------------------------------------------------------------------

#[tokio::test]
async fn facts_blank_title_and_no_meta_row_give_none_and_empty_brief() {
    let pool = test_pool().await;
    add_meeting_at(&pool, "m1", "   ", None, STARTED).await;
    add_meeting_at(&pool, "m2", "", None, STARTED).await;
    let rows = vec![row("i1", "question", "Who owns DNS?", "")];
    AssistantItemsRepository::replace_for_meeting(&pool, "m1", &rows).await.unwrap();

    let f = meeting_facts_by_id(&pool, "m1").await.unwrap();
    assert_eq!(f.saved_id.as_deref(), Some("m1"));
    assert_eq!(f.title, None);
    assert_eq!(f.brief, "");
    assert_eq!(f.rows, rows);

    let f2 = meeting_facts_by_id(&pool, "m2").await.unwrap();
    assert_eq!(f2.title, None);
    assert!(f2.rows.is_empty());
}

#[tokio::test]
async fn facts_with_title_and_brief_return_both_and_only_this_meetings_rows() {
    let pool = test_pool().await;
    add_meeting_at(&pool, "m1", "Dennis sync", None, STARTED).await;
    add_meeting_at(&pool, "m2", "Other", None, STARTED).await;
    AssistantMetaRepository::set_brief(&pool, "m1", "Plan the agenda with Dennis").await.unwrap();
    AssistantMetaRepository::set_brief(&pool, "m2", "not this brief").await.unwrap();
    let mine = vec![row("i1", "answer", "What are your fees?", ""), row("i2", "question", "Who owns DNS?", "")];
    AssistantItemsRepository::replace_for_meeting(&pool, "m1", &mine).await.unwrap();
    AssistantItemsRepository::replace_for_meeting(&pool, "m2", &[row("i3", "answer", "Elsewhere?", "")]).await.unwrap();

    let f = meeting_facts_by_id(&pool, "m1").await.unwrap();
    assert_eq!(f.saved_id.as_deref(), Some("m1"));
    assert_eq!(f.title.as_deref(), Some("Dennis sync"));
    assert_eq!(f.brief, "Plan the agenda with Dennis");
    assert_eq!(f.rows, mine);
}

// ---------------------------------------------------------------------
// file_note
// ---------------------------------------------------------------------

async fn title_of(pool: &SqlitePool, id: &str) -> String {
    sqlx::query_scalar::<_, String>("SELECT title FROM meetings WHERE id = ?").bind(id).fetch_one(pool).await.unwrap()
}

fn suggestions(current: &str, keep_current: bool) -> TitleSuggestions {
    TitleSuggestions {
        by_project: BTreeMap::new(),
        no_project: "PNC - Agenda 12/2/26".into(),
        current: current.into(),
        keep_current,
    }
}

fn draft() -> NoteDraft {
    NoteDraft { slug: "pnc-agenda".into(), markdown: "## Decisions\n\n- Ship on Tuesday".into(), project: None }
}

fn facts(title: Option<&str>) -> MeetingFacts {
    MeetingFacts { saved_id: Some("m1".into()), rows: vec![], title: title.map(str::to_string), brief: String::new() }
}

#[tokio::test]
async fn file_note_success_names_the_file_by_date_links_the_project_renames_and_records() {
    let pool = test_pool().await;
    add_meeting_at(&pool, "m1", "Zoom Meeting", None, STARTED).await;
    let vault = git_vault();
    let (d, f, s) = (draft(), facts(Some("Zoom Meeting")), suggestions("Zoom Meeting", false));
    let choice = TitleChoice { text: "PNC - Agenda 12/2/26".into(), edited: false };

    let saved = file_note(
        &pool,
        FileNoteInput {
            vault_root: vault.path(),
            date: "2026-11-03",
            draft: &d,
            facts: &f,
            transcript: "Dennis: hello there",
            project: Some("mission-control"),
            suggestions: Some(&s),
            title: Some(&choice),
            dry_run: false,
        },
    )
    .await
    .unwrap();

    assert_eq!(saved.project.as_deref(), Some("mission-control"));
    let note_path = std::path::Path::new(&saved.note_path);
    assert!(note_path.ends_with("_sources/meetings/2026-11-03-pnc-agenda.md"), "{}", saved.note_path);
    let text = std::fs::read_to_string(note_path).unwrap();
    assert!(text.starts_with("# PNC - Agenda 12/2/26\n\n- Date: 2026-11-03"), "{text}");
    assert!(text.contains("- Linked projects: [[mission-control]]"), "{text}");
    assert!(text.contains("- Ship on Tuesday"));

    let page = std::fs::read_to_string(vault.path().join("wiki/Projects/mission-control.md")).unwrap();
    assert!(page.contains("- 2026-11-03: PNC - Agenda 12/2/26: [[2026-11-03-pnc-agenda]]"), "{page}");

    assert_eq!(title_of(&pool, "m1").await, "PNC - Agenda 12/2/26");
    let meta = AssistantMetaRepository::get(&pool, "m1").await.unwrap().unwrap();
    assert_eq!(meta.vault_project.as_deref(), Some("mission-control"));
    assert_eq!(meta.vault_note_path.as_deref(), Some(saved.note_path.as_str()));
    let tpath = meta.vault_transcript_path.clone().unwrap();
    assert!(tpath.ends_with("2026-11-03-pnc-agenda_transcript.md"), "{tpath}");
    assert!(std::path::Path::new(&tpath).exists());
    assert!(meta.filed_at.as_deref().is_some_and(|t| !t.is_empty()));
}

#[tokio::test]
async fn file_note_without_suggestions_heads_with_the_meeting_title_and_never_renames() {
    let pool = test_pool().await;
    add_meeting_at(&pool, "m1", "Dennis sync", None, STARTED).await;
    let vault = git_vault();
    let (d, f) = (draft(), facts(Some("Dennis sync")));
    let choice = TitleChoice { text: "Ignored title".into(), edited: true };

    let saved = file_note(
        &pool,
        FileNoteInput {
            vault_root: vault.path(),
            date: "2026-11-03",
            draft: &d,
            facts: &f,
            transcript: "x",
            project: None,
            suggestions: None,
            title: Some(&choice),
            dry_run: false,
        },
    )
    .await
    .unwrap();

    assert_eq!(saved.project, None);
    let text = std::fs::read_to_string(&saved.note_path).unwrap();
    assert!(text.starts_with("# Dennis sync\n"), "{text}");
    assert_eq!(title_of(&pool, "m1").await, "Dennis sync");
    let meta = AssistantMetaRepository::get(&pool, "m1").await.unwrap().unwrap();
    assert_eq!(meta.vault_project, None);
    assert!(meta.filed_at.is_some());
}

#[tokio::test]
async fn file_note_dry_run_returns_paths_writes_no_file_no_meta_but_renames() {
    let pool = test_pool().await;
    add_meeting_at(&pool, "m1", "Zoom Meeting", None, STARTED).await;
    let vault = git_vault();
    let (d, f, s) = (draft(), facts(Some("Zoom Meeting")), suggestions("Zoom Meeting", false));
    let choice = TitleChoice { text: "PNC - Agenda 12/2/26".into(), edited: false };

    let saved = file_note(
        &pool,
        FileNoteInput {
            vault_root: vault.path(),
            date: "2026-11-03",
            draft: &d,
            facts: &f,
            transcript: "x",
            project: Some("mission-control"),
            suggestions: Some(&s),
            title: Some(&choice),
            dry_run: true,
        },
    )
    .await
    .unwrap();

    assert!(std::path::Path::new(&saved.note_path).ends_with("_sources/meetings/2026-11-03-pnc-agenda.md"));
    assert_eq!(saved.project.as_deref(), Some("mission-control"));
    assert!(!std::path::Path::new(&saved.note_path).exists(), "dry run writes no note");
    assert!(!vault.path().join("_sources").exists(), "dry run writes nothing in the vault");
    let page = std::fs::read_to_string(vault.path().join("wiki/Projects/mission-control.md")).unwrap();
    assert_eq!(page, "# MC\n", "the project page is untouched");
    assert_eq!(title_of(&pool, "m1").await, "PNC - Agenda 12/2/26");
    assert_eq!(AssistantMetaRepository::get(&pool, "m1").await.unwrap(), None);
}

#[tokio::test]
async fn file_note_with_a_project_missing_from_the_vault_fails_and_changes_nothing() {
    let pool = test_pool().await;
    add_meeting_at(&pool, "m1", "Zoom Meeting", None, STARTED).await;
    let vault = git_vault();
    let (d, f, s) = (draft(), facts(Some("Zoom Meeting")), suggestions("Zoom Meeting", false));
    let choice = TitleChoice { text: "PNC - Agenda 12/2/26".into(), edited: false };

    let err = file_note(
        &pool,
        FileNoteInput {
            vault_root: vault.path(),
            date: "2026-11-03",
            draft: &d,
            facts: &f,
            transcript: "x",
            project: Some("no-such-project"),
            suggestions: Some(&s),
            title: Some(&choice),
            dry_run: false,
        },
    )
    .await
    .unwrap_err();

    assert!(err.contains("no-such-project"), "{err}");
    assert_eq!(title_of(&pool, "m1").await, "Zoom Meeting", "name unchanged");
    assert_eq!(AssistantMetaRepository::get(&pool, "m1").await.unwrap(), None, "no meta row");
}

#[tokio::test]
async fn file_note_into_a_vault_that_is_not_a_git_repo_fails_and_changes_nothing() {
    let pool = test_pool().await;
    add_meeting_at(&pool, "m1", "Zoom Meeting", None, STARTED).await;
    let vault = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(vault.path().join("wiki/Projects")).unwrap();
    std::fs::write(vault.path().join("wiki/Projects/mission-control.md"), "# MC\n").unwrap();
    let (d, f, s) = (draft(), facts(Some("Zoom Meeting")), suggestions("Zoom Meeting", false));
    let choice = TitleChoice { text: "PNC - Agenda 12/2/26".into(), edited: false };

    let res = file_note(
        &pool,
        FileNoteInput {
            vault_root: vault.path(),
            date: "2026-11-03",
            draft: &d,
            facts: &f,
            transcript: "x",
            project: Some("mission-control"),
            suggestions: Some(&s),
            title: Some(&choice),
            dry_run: false,
        },
    )
    .await;

    assert!(res.is_err(), "filing needs a git vault");
    assert_eq!(title_of(&pool, "m1").await, "Zoom Meeting", "name unchanged");
    assert_eq!(AssistantMetaRepository::get(&pool, "m1").await.unwrap(), None, "no meta row");
}

// ---------------------------------------------------------------------
// apply_title_choice
// ---------------------------------------------------------------------

#[tokio::test]
async fn apply_title_renames_to_the_suggestion_while_the_name_is_unchanged() {
    let pool = test_pool().await;
    add_meeting_at(&pool, "m1", "Zoom Meeting", None, STARTED).await;
    let s = suggestions("Zoom Meeting", false);
    let choice = TitleChoice { text: "PNC - Agenda 12/2/26".into(), edited: false };
    apply_title_choice(&pool, "m1", Some(&s), Some(&choice)).await;
    assert_eq!(title_of(&pool, "m1").await, "PNC - Agenda 12/2/26");
}

#[tokio::test]
async fn apply_title_leaves_a_name_changed_since_the_draft() {
    let pool = test_pool().await;
    add_meeting_at(&pool, "m1", "My name", None, STARTED).await;
    let s = suggestions("Zoom Meeting", false);
    let choice = TitleChoice { text: "PNC - Agenda 12/2/26".into(), edited: false };
    apply_title_choice(&pool, "m1", Some(&s), Some(&choice)).await;
    assert_eq!(title_of(&pool, "m1").await, "My name");
}

#[tokio::test]
async fn apply_title_edited_choice_renames_whatever_the_name_is_unless_equal() {
    let pool = test_pool().await;
    add_meeting_at(&pool, "m1", "My name", None, STARTED).await;
    add_meeting_at(&pool, "m2", "Typed by Joseph", None, STARTED).await;
    let s = suggestions("Zoom Meeting", false);
    let choice = TitleChoice { text: "Typed by Joseph".into(), edited: true };
    apply_title_choice(&pool, "m1", Some(&s), Some(&choice)).await;
    assert_eq!(title_of(&pool, "m1").await, "Typed by Joseph");
    apply_title_choice(&pool, "m2", Some(&s), Some(&choice)).await;
    assert_eq!(title_of(&pool, "m2").await, "Typed by Joseph");
}

#[tokio::test]
async fn apply_title_does_nothing_without_both_suggestions_and_a_choice_or_for_a_missing_meeting() {
    let pool = test_pool().await;
    add_meeting_at(&pool, "m1", "Zoom Meeting", None, STARTED).await;
    let s = suggestions("Zoom Meeting", false);
    let choice = TitleChoice { text: "Typed by Joseph".into(), edited: true };
    apply_title_choice(&pool, "m1", None, Some(&choice)).await;
    apply_title_choice(&pool, "m1", Some(&s), None).await;
    apply_title_choice(&pool, "gone", Some(&s), Some(&choice)).await;
    assert_eq!(title_of(&pool, "m1").await, "Zoom Meeting");
}
