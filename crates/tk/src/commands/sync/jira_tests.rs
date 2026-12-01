use rusqlite::Connection;
use serde_json::{Value, json};

use crate::cli::{Exit, run_argv};
use crate::commands::testing::{Harness, cwd, expect_git, seed_store};
use crate::domain::mutation_state::MutationState;
use crate::domain::mutation_type::MutationType;
use crate::proc::RunOutput;
use crate::store::testing::{
    FixtureItem, FixtureMutation, FixtureRemote, TmpStore, insert_fixture_item,
    insert_fixture_mutation, insert_fixture_remote, item_count, state_of,
};

const SITE: &str = "example.atlassian.net";
const FIELDS: &str = "summary,description,issuetype,status,project,priority,issuelinks,parent";
const PRIORITIES: [(&str, &str); 4] = [("10", "A"), ("20", "B"), ("30", "C"), ("40", "D")];

#[test]
fn failure_in_a_later_batch_leaves_the_store_and_queue_intact() {
    for partial in [false, true] {
        let store = TmpStore::new("repo");
        let conn = jira_store(&store);
        let ids: Vec<_> = (1..=51).map(|id| id.to_string()).collect();
        for (index, id) in ids.iter().enumerate() {
            seed_issue(&conn, id, index > 0, "open");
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
        seed_issue(&conn, "1", false, "open");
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
        seed_issue(&conn, "1", false, "open");
        seed_issue(&conn, "2", false, "done");
        let mut observed = issue("1", case == "class");
        let moved = json!({"id":"2","key":"OTHER-2"});
        match case {
            "parent" => observed["parent"] = moved,
            "blocker" => {
                observed["issuelinks"] = json!([{"type":{"name":"Blocks"},"inwardIssue":moved}]);
            }
            _ => {}
        }

        let dir = cwd();
        let mut h = Harness::new(&dir, &store);
        expect_start(&h, &store);
        expect_bulk(&h, &["1"], batch(&["1"], vec![observed]), 0);
        if case != "class" {
            expect_metadata(&h, "1", true);
            expect_ranking(&h);
        }

        sync_fails(&mut h, expected);
        assert!(h.err().contains("tk detach"), "{}", h.err());
        assert_stored_content(&conn, "1");
        assert_eq!(field(&conn, "1", "container_id"), None);
    }
}

#[test]
fn a_newly_done_ticket_uses_project_metadata_and_the_final_priority_order() {
    let store = TmpStore::new("repo");
    let conn = jira_store(&store);
    seed_issue(&conn, "1", false, "active");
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
    expect_ranking(&h);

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
        seed_issue(&conn, id, false, "open");
    }
    queue_title_edit(&conn);
    let mut child = issue("1", false);
    child["issuetype"] = json!({"name":"Subtask","hierarchyLevel":-1,"subtask":true});
    child["parent"] = issue_ref("2");
    child["issuelinks"] = json!([{"type":{"name":"Blocks"},"inwardIssue":issue_ref("2")}]);

    let dir = cwd();
    let mut h = Harness::new(&dir, &store);
    expect_start(&h, &store);
    let ids = ["1", "2"];
    expect_bulk(&h, &ids, batch(&ids, vec![child, issue("2", false)]), 0);
    expect_metadata(&h, "1", true);
    expect_ranking(&h);

    let unavailable = "tk sync: Jira edits are unavailable in this build";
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
    expect_read(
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

fn seed_issue(conn: &Connection, id: &str, epic: bool, status: &str) {
    insert_fixture_item(
        conn,
        FixtureItem {
            id,
            display: &format!("PROJ-{id}"),
            item_class: if epic { "epic" } else { "ticket" },
            ticket_kind: (!epic).then_some("task"),
            priority: (!epic).then_some("P2"),
            title: "Stored title",
            body: "Stored body",
            backend_kind: Some("jira"),
            backend_key: Some(&format!("https://{SITE}/rest/api/3/issue/{id}")),
            origin: "backend",
            status,
            created_seq: id.parse().unwrap(),
            ..FixtureItem::default()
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

fn expect_start(h: &Harness<'_>, store: &TmpStore) {
    expect_git(h, store);
    h.runner.expect_exact(
        &["twg", "--version"],
        RunOutput {
            exit_code: 0,
            stdout: b"1.4.8\n".to_vec(),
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

fn issue_ref(id: &str) -> Value {
    json!({"id":id,"key":format!("PROJ-{id}")})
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
    expect_read(h, &args, reply, exit);
}

fn expect_read(h: &Harness<'_>, args: &[&str], reply: Value, exit: i32) {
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
    h.runner.expect_exact(&argv, output(reply, exit));
}

fn priority(index: usize) -> Value {
    let (id, name) = PRIORITIES[index];
    json!({"id":id,"name":name})
}

fn expect_metadata(h: &Harness<'_>, id: &str, available: bool) {
    let choices = (0..PRIORITIES.len()).map(priority).collect::<Vec<_>>();
    let fields = if available {
        json!([{"key":"priority","allowedValues":choices}])
    } else {
        json!([])
    };
    expect_read(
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
    expect_read(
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

fn expect_ranking(h: &Harness<'_>) {
    let witness = |index: usize| {
        let mut issue = issue_ref(&(100 + index).to_string());
        issue["priority"] = priority(index);
        issue
    };
    // C must be P0 even though the first lookup returned A.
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
        [2, 1, 0, 3].into_iter().map(witness).collect(),
    );
}
