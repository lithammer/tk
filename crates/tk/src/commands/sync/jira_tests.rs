use rusqlite::Connection;
use serde_json::{Value, json};

use crate::cli::{Exit, run_argv};
use crate::commands::testing::{Harness, cwd, expect_git, seed_store};
use crate::domain::item_class::ItemClass;
use crate::domain::mutation_state::MutationState;
use crate::domain::mutation_type::MutationType;
use crate::domain::origin::Origin;
use crate::domain::status::ItemStatus;
use crate::proc::{ProcError, RunOutput};
use crate::store::testing::{
    FixtureItem, FixtureMutation, FixtureRemote, TmpStore, insert_fixture_item,
    insert_fixture_mutation, insert_fixture_remote, item_count, mutation_count, state_of,
};

mod containment;
mod dependencies;

const SITE: &str = "example.atlassian.net";
const FIELDS: &str = "summary,description,issuetype,status,project,priority,issuelinks,parent";
const PRIORITIES: [(&str, &str); 4] = [("10", "A"), ("20", "B"), ("30", "C"), ("40", "D")];
const RANK_ORDER: [usize; 4] = [2, 1, 0, 3];
const NOT_SET_ID: &str = "99";

#[test]
fn failure_in_a_later_batch_leaves_the_store_and_queue_intact() {
    for partial in [false, true] {
        let store = TmpStore::new("repo");
        let conn = jira_store(&store);
        let ids: Vec<_> = (1..=51).map(|id| id.to_string()).collect();
        for (index, id) in ids.iter().enumerate() {
            let item_class = if index == 0 {
                ItemClass::Ticket
            } else {
                ItemClass::Epic
            };
            seed_issue(&conn, id, item_class, ItemStatus::Open);
        }
        queue_title_edit(&conn);
        let dir = cwd();
        let mut h = Harness::new(&dir, &store);
        expect_start(&h, &store);

        let ids: Vec<_> = ids.iter().map(String::as_str).collect();
        let first_batch = ids[..50]
            .iter()
            .enumerate()
            .map(|(index, id)| issue(id, index > 0))
            .collect();
        expect_bulk(&h, &ids[..50], batch(&ids[..50], first_batch), 0);
        let mut reply = batch(&ids[50..], vec![issue("51", true)]);
        let (exit, diagnostic) = if partial {
            reply["meta"]["partial"] = json!(true);
            (
                0,
                "PROJ-51: unsupported twg Jira response (bulk reply does not prove complete coverage)",
            )
        } else {
            reply["data"]["items"][0] =
                json!({"input":"51","ok":false,"error":{"message":"source denied issue"}});
            (3, "PROJ-51: Jira issue unavailable (source denied issue)")
        };
        expect_bulk(&h, &ids[50..], reply, exit);

        sync_fails(&mut h, diagnostic);
        assert_stored_content(&conn, "1");
        assert_stored_content(&conn, "50");
        assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Pending);
    }
}

#[test]
fn malformed_content_stops_pull_even_with_a_pending_title_edit() {
    for case in [
        "description omitted",
        "ADF content omitted",
        "empty summary",
    ] {
        let store = TmpStore::new("repo");
        let conn = jira_store(&store);
        seed_issue(&conn, "1", ItemClass::Ticket, ItemStatus::Open);
        queue_title_edit(&conn);

        let mut observed = issue("1", false);
        let diagnostic = match case {
            "description omitted" => {
                observed.as_object_mut().unwrap().remove("description");
                "bulk reply omitted description"
            }
            "ADF content omitted" => {
                observed["description"] = json!({"type":"doc","version":1});
                "unsupported Jira description content (missing field"
            }
            _ => {
                observed["summary"] = json!("");
                "Jira returned an empty summary"
            }
        };
        let dir = cwd();
        let mut h = Harness::new(&dir, &store);
        expect_start(&h, &store);
        expect_bulk(&h, &["1"], batch(&["1"], vec![observed]), 0);

        sync_fails(&mut h, diagnostic);
        assert!(h.err().contains("PROJ-1"), "{}", h.err());
        assert_stored_content(&conn, "1");
        assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Pending);
    }
}

#[test]
fn class_drift_and_moved_done_endpoints_stop_the_merge() {
    for (case, expected) in [
        ("class", "PROJ-1: Jira now reports Epic for a bound Ticket"),
        ("parent", "PROJ-1: linked issue PROJ-2 is now OTHER-2"),
        ("blocker", "PROJ-1: linked issue PROJ-2 is now OTHER-2"),
    ] {
        let store = TmpStore::new("repo");
        let conn = jira_store(&store);
        seed_issue(&conn, "1", ItemClass::Ticket, ItemStatus::Open);
        seed_issue(&conn, "2", ItemClass::Ticket, ItemStatus::Done);
        let mut observed = issue("1", case == "class");
        let moved = json!({"id":"2","key":"OTHER-2"});
        match case {
            "parent" => observed["parent"] = moved,
            "blocker" => {
                observed["issuelinks"] = json!([jira_block_link(moved)]);
            }
            _ => {}
        }

        let dir = cwd();
        let mut h = Harness::new(&dir, &store);
        expect_start(&h, &store);
        expect_bulk(&h, &["1"], batch(&["1"], vec![observed]), 0);

        sync_fails(&mut h, expected);
        assert!(h.err().contains("tk detach"), "{}", h.err());
        assert_stored_content(&conn, "1");
        assert_eq!(field(&conn, "1", "container_id"), None);
    }
}

#[test]
fn done_content_refresh_checks_jira_binding_without_reading_other_fields() {
    let store = TmpStore::new("repo");
    let conn = jira_store(&store);
    seed_issue(&conn, "1", ItemClass::Ticket, ItemStatus::Done);
    conn.execute(
        "update items set content_refresh_pending = 1 where id = '1'",
        [],
    )
    .unwrap();
    let subtask = json!({
        "id":"1","key":"PROJ-1","url":format!("https://{SITE}/browse/PROJ-1"),
        "summary":"Remote subtask","description":null,"project":{"key":"PROJ"},
        "issuetype":{"name":"Sub-task","hierarchyLevel":-1,"subtask":true}
    });
    let mut moved = subtask.clone();
    moved["key"] = json!("OTHER-1");
    moved["url"] = json!(format!("https://{SITE}/browse/OTHER-1"));
    moved["project"]["key"] = json!("OTHER");
    let mut epic = subtask.clone();
    epic["issuetype"] = json!({"name":"Epic","hierarchyLevel":1,"subtask":false});
    let dir = cwd();
    for (record, diagnostic) in [
        (moved, Some("PROJ-1: Jira returned OTHER-1")),
        (
            epic,
            Some("PROJ-1: Jira now reports Epic for a bound Ticket"),
        ),
        (subtask, None),
    ] {
        let mut h = Harness::new(&dir, &store);
        expect_start(&h, &store);
        h.runner.expect_fields(
            &workitem_argv(&[
                "get",
                "1",
                "--fields",
                "summary,description,issuetype,project",
            ]),
            "--fields",
            output(
                envelope(
                    "get",
                    json!({"issueIdOrKey":"1"}),
                    json!({}),
                    json!([record]),
                ),
                0,
            ),
        );
        if let Some(diagnostic) = diagnostic {
            sync_fails(&mut h, diagnostic);
            assert_stored_content(&conn, "1");
        } else {
            assert_eq!(run(&mut h, &["sync"]), Exit::Ok, "{}", h.err());
            assert_eq!(
                field(&conn, "1", "title").as_deref(),
                Some("Remote subtask")
            );
            assert_eq!(field(&conn, "1", "body").as_deref(), Some(""));
            assert_eq!(field(&conn, "1", "status").as_deref(), Some("done"));
        }
        h.runner.assert_all_consumed();
    }
}

#[test]
fn a_newly_done_ticket_uses_project_metadata_and_the_final_priority_order() {
    let store = TmpStore::new("repo");
    let conn = jira_store(&store);
    seed_issue(&conn, "1", ItemClass::Ticket, ItemStatus::Active);
    let mut closed = issue("1", false);
    closed["status"]["statusCategory"]["key"] = json!("done");
    closed["priority"] = priority(2);
    let dir = cwd();
    let mut h = Harness::new(&dir, &store);
    expect_start(&h, &store);
    expect_bulk(&h, &["1"], batch(&["1"], vec![closed]), 0);
    expect_metadata(&h, "1", false);
    expect_query(
        &h,
        r#"project = "PROJ" AND id NOT IN (1) AND statusCategory != Done ORDER BY updated DESC"#,
        1,
        "key",
        vec![issue_ref("900")],
    );
    expect_metadata(&h, "900", true);
    expect_ranking(&h, RANK_ORDER);

    assert_eq!(run(&mut h, &["sync"]), Exit::Ok, "{}", h.err());
    assert_eq!(h.out(), "Sync complete: 1 pulled, 0 applied.\n");
    assert_eq!(field(&conn, "1", "priority").as_deref(), Some("P0"));
    assert_eq!(field(&conn, "1", "status").as_deref(), Some("done"));
    assert_eq!(field(&conn, "1", "work_state").as_deref(), Some("idle"));
    assert_eq!(item_count(&conn).unwrap(), 1);
    h.runner.assert_all_consumed();
}

#[test]
fn sync_reports_skipped_relationships_before_an_unavailable_edit() {
    let store = TmpStore::new("repo");
    let conn = jira_store(&store);
    for id in ["1", "2"] {
        seed_issue(&conn, id, ItemClass::Ticket, ItemStatus::Open);
    }
    insert_fixture_mutation(
        &conn,
        FixtureMutation {
            payload_json: r#"{"status":"open"}"#,
            ..FixtureMutation::new(MutationType::SetItemStatus, "1")
        },
    )
    .unwrap();
    let mut child = issue("1", false);
    child["issuetype"] = json!({"name":"Subtask","hierarchyLevel":-1,"subtask":true});
    child["parent"] = issue_ref("2");
    let link = jira_block_link(issue_ref("2"));
    let link_type = link["type"].clone();
    child["issuelinks"] = json!([link]);

    let dir = cwd();
    let mut h = Harness::new(&dir, &store);
    expect_start(&h, &store);
    let ids = ["1", "2"];
    expect_bulk(&h, &ids, batch(&ids, vec![child, issue("2", false)]), 0);
    expect_link_types(&h, vec![link_type]);

    let unavailable = "tk sync: this Jira edit is unavailable in this build";
    sync_fails(&mut h, unavailable);
    let errors = h.err();
    let warning = "warning: did not import Containment PROJ-1 held by PROJ-2";
    assert!(
        matches!((errors.find(warning), errors.find(unavailable)),
        (Some(warning), Some(edit)) if warning < edit),
        "{errors}"
    );
    assert_eq!(field(&conn, "1", "container_id"), None);
    assert_eq!(field(&conn, "1", "body").as_deref(), Some(""));
    assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Pending);
}

#[test]
fn adopt_escapes_control_characters_in_structured_jira_errors() {
    let store = TmpStore::new("repo");
    let _conn = jira_store(&store);
    let dir = cwd();
    let mut h = Harness::new(&dir, &store);
    expect_start(&h, &store);
    let mut reply = envelope("get", json!({}), json!({}), Value::Null);
    reply["error"] = json!({"message":"read refused\u{7}"});
    expect_workitem(
        &h,
        &[
            "get",
            "PROJ-1",
            "--fields",
            "summary,description,issuetype,status,project",
        ],
        reply,
        0,
    );

    assert_eq!(run(&mut h, &["adopt", "PROJ-1"]), Exit::Failure);
    assert!(h.err().contains("read refused"), "{}", h.err());
    assert!(
        !h.stderr.contains(&7),
        "structured Jira errors must escape BEL"
    );
    h.runner.assert_all_consumed();
}

#[test]
fn explicit_jira_priority_edits_use_current_rank_even_when_the_store_matches() {
    for after_adopt in [true, false] {
        let store = TmpStore::new("repo");
        let conn = jira_store(&store);
        let dir = cwd();
        let mut h = Harness::new(&dir, &store);
        let mut upstream = issue("1", false);
        upstream["priority"] = priority(2);
        if after_adopt {
            expect_start(&h, &store);
            expect_get(&h, "PROJ-1", false, upstream.clone());
            assert_eq!(run(&mut h, &["adopt", "PROJ-1"]), Exit::Ok, "{}", h.err());
        } else {
            seed_issue(&conn, "1", ItemClass::Ticket, ItemStatus::Open);
            conn.execute("UPDATE items SET priority = 'P1' WHERE id = '1'", [])
                .unwrap();
        }

        let id: String = conn
            .query_row("SELECT id FROM items", [], |row| row.get(0))
            .unwrap();
        let (edit, local_priority, jira_id, delivery_order) = if after_adopt {
            (vec!["--no-priority"], None, NOT_SET_ID, RANK_ORDER)
        } else {
            (vec!["--priority", "P1"], Some("P1"), "10", [3, 0, 2, 1])
        };
        assert_eq!(field(&conn, &id, "priority").as_deref(), local_priority);
        let mut args = vec!["update", "PROJ-1"];
        args.extend(edit);
        expect_git(&h, &store);
        assert_eq!(run(&mut h, &args), Exit::Ok, "{}", h.err());
        assert_eq!(mutation_count(&conn).unwrap(), 1);
        assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Pending);

        expect_start(&h, &store);
        expect_bulk(&h, &["1"], batch(&["1"], vec![upstream.clone()]), 0);
        expect_metadata(&h, "1", true);
        expect_ranking(&h, RANK_ORDER);
        if after_adopt {
            expect_get(&h, "1", true, upstream.clone());
        }
        expect_metadata(&h, "1", true);
        if !after_adopt {
            // A moves to P1 after Pull. Reusing the Pull rank would send B.
            expect_ranking(&h, delivery_order);
        }
        expect_get(&h, "1", false, upstream.clone());
        expect_workitem(
            &h,
            &["update", "--id", "1", "--priority", jira_id],
            update_receipt(&["priority"]),
            0,
        );
        assert_eq!(run(&mut h, &["sync"]), Exit::Ok, "{}", h.err());
        assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Applied);
        assert_eq!(field(&conn, &id, "priority").as_deref(), local_priority);
        h.runner.assert_all_consumed();

        upstream["priority"] = if after_adopt { not_set() } else { priority(0) };
        expect_start(&h, &store);
        expect_bulk(&h, &["1"], batch(&["1"], vec![upstream]), 0);
        expect_metadata(&h, "1", true);
        expect_ranking(&h, delivery_order);
        assert_eq!(run(&mut h, &["sync"]), Exit::Ok, "{}", h.err());
        assert!(h.out().contains("1 pulled, 0 applied."), "{}", h.out());
        assert_eq!(field(&conn, &id, "priority").as_deref(), local_priority);
        h.runner.assert_all_consumed();
    }
}

#[test]
fn priority_clear_requires_valid_unset_evidence() {
    for unset in [Value::Null, not_set()] {
        let store = TmpStore::new("repo");
        let conn = jira_store(&store);
        seed_issue(&conn, "1", ItemClass::Ticket, ItemStatus::Done);
        let dir = cwd();
        let mut h = Harness::new(&dir, &store);
        expect_git(&h, &store);
        assert_eq!(
            run(&mut h, &["update", "PROJ-1", "--no-priority"]),
            Exit::Ok
        );

        let mut upstream = done_issue();
        upstream["priority"] = json!({"id":"garbage","name":"Not Set"});
        expect_start(&h, &store);
        expect_get(&h, "1", true, upstream.clone());
        assert_eq!(run(&mut h, &["sync"]), Exit::Failure);
        assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Failed);
        assert_log_contains(&mut h, &store, "get reply has an invalid Priority ID");
        h.runner.assert_all_consumed();

        upstream["priority"] = unset;
        expect_start(&h, &store);
        expect_get(&h, "1", true, upstream);
        assert_eq!(run(&mut h, &["sync"]), Exit::Ok, "{}", h.err());
        assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Applied);
        h.runner.assert_all_consumed();
    }
}

#[test]
fn unrepresentable_jira_body_stops_a_combined_edit_before_writing() {
    for (markdown, diagnostic) in [
        ("> # Heading", "Jira blockquote cannot contain a heading"),
        (">", "Jira blockquote needs at least one block"),
        (
            "- lead\n\n  # Heading",
            "Jira listItem cannot contain a heading",
        ),
        (
            "**&#32;marked&#32;**",
            "body cannot round-trip between Markdown and Jira ADF",
        ),
    ] {
        let store = TmpStore::new("repo");
        let conn = jira_store(&store);
        seed_issue(&conn, "1", ItemClass::Ticket, ItemStatus::Done);
        let dir = cwd();
        let mut h = Harness::new(&dir, &store);

        expect_git(&h, &store);
        let body = format!("--body={markdown}");
        assert_eq!(
            run(&mut h, &["update", "PROJ-1", "--title", "New title", &body]),
            Exit::Ok
        );
        expect_start(&h, &store);
        assert_eq!(run(&mut h, &["sync"]), Exit::Failure, "{markdown:?}");
        assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Failed);
        assert_log_contains(&mut h, &store, diagnostic);
        h.runner.assert_all_consumed();
    }
}

#[test]
fn sync_sends_emphasis_before_links_and_inline_code() {
    for (markdown, mark) in [
        (
            "*alpha.*[label](https://example.test/)",
            json!({"type":"link","attrs":{"href":"https://example.test/"}}),
        ),
        ("*alpha.*`label`", json!({"type":"code"})),
    ] {
        let store = TmpStore::new("repo");
        let conn = jira_store(&store);
        seed_issue(&conn, "1", ItemClass::Ticket, ItemStatus::Done);
        let dir = cwd();
        let mut h = Harness::new(&dir, &store);
        expect_git(&h, &store);
        assert_eq!(
            run(&mut h, &["update", "PROJ-1", "--body", markdown]),
            Exit::Ok
        );

        let description = json!({"type":"doc","version":1,"content":[
            {"type":"paragraph","content":[
                {"type":"text","text":"alpha.","marks":[{"type":"em"}]},
                {"type":"text","text":"label","marks":[mark]}
            ]}
        ]});
        let payload = json!({"description":description}).to_string();
        expect_start(&h, &store);
        expect_get(&h, "1", false, done_issue());
        expect_workitem(
            &h,
            &["update", "--id", "1", "--fields-json", &payload],
            update_receipt(&["description"]),
            0,
        );

        assert_eq!(
            run(&mut h, &["sync"]),
            Exit::Ok,
            "sync did not apply body {markdown:?}"
        );
        assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Applied);
        h.runner.assert_all_consumed();
    }
}

#[test]
fn apply_checks_the_issue_even_when_done_items_skip_pull() {
    for (change, diagnostic) in [
        ("id", "different numeric issue ID"),
        ("key", "different key or outside"),
        ("project", "different key or outside"),
        ("site", "different key or outside"),
        ("class", "issue class changed"),
        ("omitted body", "get reply omitted description"),
        ("unsupported body", "unsupported Jira description content"),
    ] {
        let store = TmpStore::new("repo");
        let conn = jira_store(&store);
        seed_issue(&conn, "1", ItemClass::Ticket, ItemStatus::Done);
        queue_title_edit(&conn);
        let mut upstream = done_issue();
        match change {
            "id" => upstream["id"] = json!("99"),
            "key" => {
                upstream["key"] = json!("PROJ-9");
                upstream["url"] = json!(format!("https://{SITE}/browse/PROJ-9"));
            }
            "project" => upstream["project"]["key"] = json!("OTHER"),
            "site" => upstream["url"] = json!("https://other.atlassian.net/browse/PROJ-1"),
            "class" => {
                upstream["issuetype"] = json!({"name":"Epic","hierarchyLevel":1,"subtask":false});
            }
            "omitted body" => {
                upstream.as_object_mut().unwrap().remove("description");
            }
            "unsupported body" => {
                upstream["description"] =
                    json!({"type":"doc","version":1,"content":[{"type":"panel"}]});
            }
            _ => unreachable!(),
        }
        let dir = cwd();
        let mut h = Harness::new(&dir, &store);
        expect_start(&h, &store);
        expect_get(&h, "1", false, upstream);
        assert_eq!(run(&mut h, &["sync"]), Exit::Failure, "{change}");
        assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Failed);
        assert_log_contains(&mut h, &store, diagnostic);
        h.runner.assert_all_consumed();
    }
}

#[test]
fn close_retry_accepts_done_after_a_lost_reply() {
    let store = TmpStore::new("repo");
    let conn = jira_store(&store);
    seed_issue(&conn, "1", ItemClass::Ticket, ItemStatus::Open);
    let dir = cwd();
    let mut h = Harness::new(&dir, &store);
    let closing_reason = "Fixed upstream";
    expect_git(&h, &store);
    assert_eq!(
        run(&mut h, &["done", "PROJ-1", "-m", closing_reason]),
        Exit::Ok,
        "{}",
        h.err()
    );

    expect_start(&h, &store);
    expect_get(&h, "1", false, issue("1", false));
    let discovery = envelope(
        "transition",
        json!({"idOrKey":"1"}),
        json!({}),
        json!({"transitions":[{"id":"31","toName":"Done","category":"Done"}]}),
    );
    expect_workitem(&h, &["transition", "--id", "1"], discovery, 0);
    expect_get(&h, "1", false, issue("1", false));
    let mut lost_reply = envelope("transition", json!({"idOrKey":"1"}), json!({}), Value::Null);
    lost_reply["error"] = json!({"message":"reply lost"});
    expect_workitem(
        &h,
        &["transition", "--id", "1", "--transition-id", "31"],
        lost_reply,
        3,
    );
    assert_eq!(run(&mut h, &["sync"]), Exit::Failure, "{}", h.out());
    assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Failed);
    assert_log_contains(
        &mut h,
        &store,
        "Jira did not confirm the close (reply lost)",
    );

    expect_start(&h, &store);
    let mut closed = done_issue();
    closed["status"]["name"] = json!("Closed");
    closed["resolution"] = json!({"name":"Duplicate"});
    closed["description"] = json!({
        "type":"doc","version":1,"content":[{
            "type":"panel","attrs":{"panelType":"info"},
            "content":[{"type":"paragraph","content":[{"type":"text","text":"See notes"}]}]
        }]
    });
    expect_get(&h, "1", false, closed);
    h.stdout.clear();
    assert_eq!(
        run(&mut h, &["sync"]),
        Exit::Ok,
        "retry stopped: {}",
        h.out()
    );
    assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Applied);
    assert_eq!(
        field(&conn, "1", "closing_reason").as_deref(),
        Some(closing_reason)
    );
    h.runner.assert_all_consumed();
}

#[test]
fn incomplete_jira_receipts_hold_later_edits_until_a_confirmed_retry() {
    let store = TmpStore::new("repo");
    let conn = jira_store(&store);
    seed_issue(&conn, "1", ItemClass::Ticket, ItemStatus::Done);
    let dir = cwd();
    let mut h = Harness::new(&dir, &store);
    expect_git(&h, &store);
    assert_eq!(
        run(
            &mut h,
            &[
                "update", "PROJ-1", "--title", "Desired", "--body", "New body"
            ]
        ),
        Exit::Ok
    );
    expect_git(&h, &store);
    assert_eq!(
        run(&mut h, &["update", "PROJ-1", "--title", "Later title"]),
        Exit::Ok
    );
    let description = json!({"type":"doc","version":1,"content":[
        {"type":"paragraph","content":[{"type":"text","text":"New body"}]}
    ]});
    let payload = json!({"summary":"Desired","description":description}).to_string();
    let update = ["update", "--id", "1", "--fields-json", &payload];
    let fields = ["description", "summary"];
    let mut upstream = done_issue();
    for case in [
        "partial write",
        "other issue",
        "wrong fields",
        "partial envelope",
        "missing field result",
        "extra field result",
        "duplicate field result",
        "failed field",
        "failed receipt",
        "nonzero exit",
    ] {
        let mut receipt = update_receipt(&fields);
        let mut exit = 0;
        match case {
            "partial write" => {
                receipt["data"]["results"][0]["success"] = json!(false);
                receipt["data"]["results"][0]["error"] = json!({"message":"description refused"});
                receipt["data"]["success"] = json!(false);
                exit = 3;
            }
            "other issue" => receipt["data"]["issue"]["issueId"] = json!("99"),
            "wrong fields" => receipt["request"]["fields"] = json!(["description", "priority"]),
            "partial envelope" => receipt["meta"]["partial"] = json!(true),
            "missing field result" => {
                receipt["data"]["results"].as_array_mut().unwrap().pop();
            }
            "extra field result" | "duplicate field result" => {
                let field = if case == "extra field result" {
                    "priority"
                } else {
                    "summary"
                };
                receipt["data"]["results"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"fieldId":field,"success":true}));
            }
            "failed field" => receipt["data"]["results"][0]["success"] = json!(false),
            "failed receipt" => receipt["data"]["success"] = json!(false),
            "nonzero exit" => exit = 1,
            _ => unreachable!(),
        }

        expect_start(&h, &store);
        expect_get(&h, "1", false, upstream.clone());
        expect_workitem(&h, &update, receipt, exit);
        assert_eq!(
            run(&mut h, &["sync"]),
            Exit::Failure,
            "{case} did not stop sync"
        );
        assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Failed);
        assert_eq!(state_of(&conn, 2).unwrap(), MutationState::Pending);
        if case == "partial write" {
            assert_log_contains(&mut h, &store, "description refused");
            upstream["summary"] = json!("Desired");
        }
        if case == "duplicate field result" {
            assert_log_contains(
                &mut h,
                &store,
                "update receipt lacks one result for summary",
            );
        }
        h.runner.assert_all_consumed();
    }

    expect_start(&h, &store);
    expect_get(&h, "1", false, upstream.clone());
    h.runner.expect_error(
        &[
            "twg",
            "jira",
            "workitem",
            "update",
            "--id",
            "1",
            "--fields-json",
            &payload,
        ],
        ProcError::OutcomeUnobserved,
    );
    sync_fails(&mut h, "outcome could not be observed");
    assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Failed);
    assert_eq!(state_of(&conn, 2).unwrap(), MutationState::Pending);

    expect_start(&h, &store);
    expect_get(&h, "1", false, upstream.clone());
    expect_workitem(&h, &update, update_receipt(&fields), 0);
    upstream["description"] = description;
    expect_get(&h, "1", false, upstream);
    expect_workitem(
        &h,
        &[
            "update",
            "--id",
            "1",
            "--fields-json",
            r#"{"summary":"Later title"}"#,
        ],
        update_receipt(&["summary"]),
        0,
    );
    assert_eq!(run(&mut h, &["sync"]), Exit::Ok, "{}", h.err());
    assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Applied);
    assert_eq!(state_of(&conn, 2).unwrap(), MutationState::Applied);
    h.runner.assert_all_consumed();
}

#[test]
fn twg_setup_errors_keep_the_edit_pending_until_retry() {
    for (version, exit_code, diagnostic) in [
        ("2.0.0\n", 0, "unsupported twg version"),
        ("", 1, "twg --version: twg exited 1"),
        ("1.4.8\n", 0, "unsupported twg version"),
    ] {
        let store = TmpStore::new("repo");
        let conn = jira_store(&store);
        seed_issue(&conn, "1", ItemClass::Ticket, ItemStatus::Done);
        let dir = cwd();
        let mut h = Harness::new(&dir, &store);
        let needs_file_input = version == "1.4.8\n";
        if needs_file_input {
            expect_git(&h, &store);
            assert_eq!(
                run(&mut h, &["update", "PROJ-1", "--body", &"b".repeat(14_000)]),
                Exit::Ok
            );
        } else {
            queue_title_edit(&conn);
        }
        expect_git(&h, &store);
        h.runner.expect_exact(
            &["twg", "--version"],
            RunOutput {
                exit_code,
                stdout: version.as_bytes().to_vec(),
                stderr: Vec::new(),
            },
        );
        sync_fails(&mut h, diagnostic);
        assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Pending);

        expect_start(&h, &store);
        expect_get(&h, "1", false, done_issue());
        if needs_file_input {
            h.runner.expect(
                &[
                    "twg",
                    "jira",
                    "workitem",
                    "update",
                    "--id",
                    "1",
                    "--fields-json-input",
                ],
                output(update_receipt(&["description"]), 0),
            );
        } else {
            expect_workitem(
                &h,
                &[
                    "update",
                    "--id",
                    "1",
                    "--fields-json",
                    r#"{"summary":"Stored title"}"#,
                ],
                update_receipt(&["summary"]),
                0,
            );
        }
        assert_eq!(run(&mut h, &["sync"]), Exit::Ok, "{}", h.err());
        assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Applied);
        h.runner.assert_all_consumed();
    }
}

fn jira_store(store: &TmpStore) -> Connection {
    let conn = seed_store(store);
    insert_fixture_remote(
        &conn,
        FixtureRemote {
            backend_kind: "jira",
            config_json: r#"{"site":"example.atlassian.net","project":"PROJ","done_status":"Done"}"#,
            ..FixtureRemote::default()
        },
    )
    .unwrap();
    conn
}

fn seed_issue(conn: &Connection, id: &str, item_class: ItemClass, status: ItemStatus) {
    insert_fixture_item(
        conn,
        FixtureItem {
            id,
            display: &format!("PROJ-{id}"),
            title: "Stored title",
            body: "Stored body",
            backend_kind: Some("jira"),
            backend_key: Some(&format!("https://{SITE}/rest/api/3/issue/{id}")),
            origin: Origin::Backend,
            status,
            created_seq: id.parse().unwrap(),
            ..FixtureItem::for_class(item_class)
        },
    )
    .unwrap();
}

fn queue_title_edit(conn: &Connection) {
    insert_fixture_mutation(
        conn,
        FixtureMutation {
            payload_json: r#"{"title":"Stored title"}"#,
            ..FixtureMutation::new(MutationType::UpdateTicket, "1")
        },
    )
    .unwrap();
}

fn field(conn: &Connection, id: &str, column: &str) -> Option<String> {
    conn.query_row(
        &format!("select {column} from items where id = ?1"),
        [id],
        |row| row.get(0),
    )
    .unwrap()
}

fn assert_stored_content(conn: &Connection, id: &str) {
    assert_eq!(
        field(conn, id, "title").as_deref(),
        Some("Stored title"),
        "{id}"
    );
    assert_eq!(
        field(conn, id, "body").as_deref(),
        Some("Stored body"),
        "{id}"
    );
}

fn run(h: &mut Harness<'_>, args: &[&str]) -> Exit {
    run_argv(
        h.deps(),
        &args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>(),
    )
    .unwrap()
}

fn sync_fails(h: &mut Harness<'_>, diagnostic: &str) {
    assert_eq!(run(h, &["sync"]), Exit::Failure, "{}", h.out());
    assert!(h.err().contains(diagnostic), "{}", h.err());
    h.runner.assert_all_consumed();
}

fn assert_log_contains(h: &mut Harness<'_>, store: &TmpStore, diagnostic: &str) {
    expect_git(h, store);
    assert_eq!(run(h, &["sync", "log"]), Exit::Ok);
    assert!(
        h.out().contains(diagnostic),
        "expected {diagnostic:?} in {}",
        h.out()
    );
}

fn expect_start(h: &Harness<'_>, store: &TmpStore) {
    expect_git(h, store);
    h.runner.expect_exact(
        &["twg", "--version"],
        RunOutput {
            exit_code: 0,
            stdout: b"1.5.0\n".to_vec(),
            stderr: Vec::new(),
        },
    );
}

fn output(reply: Value, exit_code: i32) -> RunOutput {
    RunOutput {
        exit_code,
        stdout: reply.to_string().into_bytes(),
        stderr: Vec::new(),
    }
}

fn envelope(command: &str, mut request: Value, mut meta: Value, data: Value) -> Value {
    request["site"] = json!(SITE);
    meta["sourceMode"] = json!("native");
    json!({
        "apiVersion":"v2", "command":format!("jira.workitem.{command}"),
        "request":request, "meta":meta, "data":data
    })
}

fn issue(id: &str, epic: bool) -> Value {
    json!({
        "id":id, "key":format!("PROJ-{id}"), "url":format!("https://{SITE}/browse/PROJ-{id}"),
        "summary":format!("Remote title {id}"), "description":null, "project":{"key":"PROJ"},
        "issuetype":{"name":if epic {"Epic"} else {"Task"},"hierarchyLevel":i32::from(epic),"subtask":false},
        "status":{"statusCategory":{"key":"new"}}, "priority":null, "parent":null, "issuelinks":[]
    })
}

fn done_issue() -> Value {
    let mut record = issue("1", false);
    record["status"]["statusCategory"]["key"] = json!("done");
    record
}

fn issue_ref(id: &str) -> Value {
    json!({"id":id,"key":format!("PROJ-{id}")})
}

fn jira_block_link(inward: Value) -> Value {
    json!({
        "id":"12001",
        "type":{"id":"10000","name":"Blocks","inward":"is blocked by","outward":"blocks"},
        "inwardIssue":inward
    })
}

fn batch(ids: &[&str], issues: Vec<Value>) -> Value {
    let count = ids.len();
    let counts = json!({"requested":count,"returned":count,"succeeded":count,"failed":0,"omitted":0,"truncated":0});
    let items = ids
        .iter()
        .zip(issues)
        .map(|(id, data)| json!({"input":id,"ok":true,"data":data}))
        .collect::<Vec<_>>();
    envelope(
        "bulk-get",
        json!({"issueIdsOrKeys":ids, "fields":FIELDS.split(',').collect::<Vec<_>>()}),
        json!({"acquisition":counts, "evidence":{"coverage":{"status":"complete","covered":ids},"truncation":{"truncated":false}}}),
        json!({"items":items, "summary":counts}),
    )
}

fn expect_bulk(h: &Harness<'_>, ids: &[&str], reply: Value, exit: i32) {
    let mut args = vec!["bulk-get"];
    args.extend_from_slice(ids);
    args.extend(["--fields", FIELDS]);
    expect_workitem(h, &args, reply, exit);
}

fn expect_get(h: &Harness<'_>, selector: &str, with_priority: bool, record: Value) {
    let fields = if with_priority {
        "summary,description,issuetype,status,project,priority"
    } else {
        "summary,description,issuetype,status,project"
    };
    expect_workitem(
        h,
        &["get", selector, "--fields", fields],
        envelope(
            "get",
            json!({"issueIdOrKey":selector}),
            json!({}),
            json!([record]),
        ),
        0,
    );
}

fn update_receipt(fields: &[&str]) -> Value {
    let results: Vec<_> = fields
        .iter()
        .map(|field| json!({"fieldId":field,"success":true}))
        .collect();
    json!({
        "apiVersion":"v2",
        "command":"jira.workitem.update",
        "request":{"issueKey":"PROJ-1","fields":fields},
        "meta":{"sourceMode":"native"},
        "data":{"issue":{"key":"PROJ-1","issueId":"1"},"results":results,"success":true}
    })
}

fn expect_workitem(h: &Harness<'_>, args: &[&str], reply: Value, exit: i32) {
    h.runner
        .expect_exact(&workitem_argv(args), output(reply, exit));
}

fn expect_link_types(h: &Harness<'_>, types: Vec<Value>) {
    let cloud_id = "521b607d-4c62-44cc-b47c-6e086917a67d";
    let mut reply = envelope("link-types.query", json!({}), json!({}), json!(types));
    reply["request"] = json!({"site":cloud_id,"cloudId":cloud_id});
    expect_workitem(h, &["link-types", "query"], reply, 0);
}

fn workitem_argv<'a>(args: &[&'a str]) -> Vec<&'a str> {
    let mut argv = vec!["twg", "jira", "workitem"];
    argv.extend_from_slice(args);
    argv.extend([
        "--site",
        SITE,
        "-o",
        "json",
        "--output-summary",
        "none",
        "--api-version",
        "v2",
    ]);
    argv
}

fn priority(index: usize) -> Value {
    let (id, name) = PRIORITIES[index];
    json!({"id":id,"name":name})
}

fn not_set() -> Value {
    json!({"id":NOT_SET_ID,"name":"Not Set"})
}

fn expect_metadata(h: &Harness<'_>, id: &str, available: bool) {
    let choices: Vec<_> = (0..PRIORITIES.len())
        .map(priority)
        .chain([not_set()])
        .collect();
    let fields = if available {
        json!([{"key":"priority","allowedValues":choices}])
    } else {
        json!([])
    };
    expect_workitem(
        h,
        &[
            "field",
            "update-metadata",
            "--id",
            id,
            "--include-system-fields",
        ],
        envelope(
            "field.update-metadata",
            json!({"id":id,"includeSystemFields":true}),
            json!({}),
            json!({"fields":fields}),
        ),
        0,
    );
}

fn expect_query(h: &Harness<'_>, jql: &str, limit: u64, field: &str, rows: Vec<Value>) {
    expect_workitem(
        h,
        &[
            "query",
            "--jql",
            jql,
            "--limit",
            &limit.to_string(),
            "--fields",
            field,
        ],
        envelope(
            "query",
            json!({"jql":jql,"maxResults":limit,"fields":[field]}),
            json!({}),
            json!({"issues":rows}),
        ),
        0,
    );
}

fn expect_ranking(h: &Harness<'_>, ordered: [usize; 4]) {
    let witness = |index: usize| {
        let mut issue = issue_ref(&(100 + index).to_string());
        issue["priority"] = priority(index);
        issue
    };
    // The witness replies prove coverage. The final reply decides rank.
    for (ids, index) in [
        ("10, 20, 30, 40", 0),
        ("20, 30, 40", 2),
        ("20, 40", 1),
        ("40", 3),
    ] {
        let jql = format!(r#"project = "PROJ" AND priority IN ({ids}) ORDER BY priority DESC"#);
        expect_query(h, &jql, 1, "priority", vec![witness(index)]);
    }
    expect_query(
        h,
        r#"project = "PROJ" AND id IN (100, 101, 102, 103) ORDER BY priority DESC"#,
        4,
        "priority",
        ordered.into_iter().map(witness).collect(),
    );
}
