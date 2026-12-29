use super::*;

const PARENT_FIELDS: &str = "summary,description,issuetype,status,project,parent";

#[test]
fn omitted_parent_clear_uses_bound_receipt_or_search() {
    for valid_receipt in [true, false] {
        let store = TmpStore::new("repo");
        let conn = jira_store(&store);
        seed_issue(&conn, "1", ItemClass::Ticket, ItemStatus::Done);
        seed_issue(&conn, "2", ItemClass::Epic, ItemStatus::Done);
        conn.execute(
            "update items set container_id = '2', container_class = 'epic' where id = '1'",
            [],
        )
        .unwrap();
        let dir = cwd();
        let mut h = Harness::new(&dir, &store);
        run_local(&mut h, &store, &["update", "PROJ-1", "--no-parent"]);
        expect_start(&h, &store);
        expect_parent_read(&h, "1", issue_with_parent("1", "Task", Some("2")));
        let mut receipt = update_receipt(&["parent"]);
        if !valid_receipt {
            receipt["data"]["issue"]["issueId"] = json!("23");
        }
        expect_parent_update(&h, "1", None, receipt);
        let mut cleared = issue("1", false);
        cleared.as_object_mut().unwrap().remove("parent");
        expect_parent_read(&h, "1", cleared);
        if !valid_receipt {
            expect_query(
                &h,
                r#"project = "PROJ" AND id IN (1) AND parent IS EMPTY"#,
                1,
                "key",
                vec![issue_ref("1")],
            );
        }
        assert_eq!(run(&mut h, &["sync"]), Exit::Ok, "{}", h.err());
        assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Applied);
        h.runner.assert_all_consumed();
    }
}

#[test]
fn promoting_epic_children_applies_held_subtask_attachment() {
    let store = TmpStore::new("repo");
    let conn = jira_store(&store);
    seed_issue(&conn, "20", ItemClass::Ticket, ItemStatus::Done);
    let dir = cwd();
    let mut h = Harness::new(&dir, &store);
    run_local(&mut h, &store, &["add", "--epic", "-m", "Epic"]);
    run_local(&mut h, &store, &["add", "-m", "Task", "--parent", "tk-1"]);
    run_local(&mut h, &store, &["update", "PROJ-20", "--parent", "tk-2"]);
    expect_start(&h, &store);
    expect_get(
        &h,
        "20",
        false,
        issue_with_parent("20", "Sub-task", Some("99")),
    );
    expect_project_issue_types(&h);
    expect_create(&h, "11", true, "Epic");
    expect_create(&h, "12", false, "Task");
    for (id, parent, kind, before) in [
        ("12", "11", "Task", None),
        ("20", "12", "Sub-task", Some("99")),
    ] {
        expect_parent_read(&h, id, issue_with_parent(id, kind, before));
        expect_get(&h, parent, false, issue(parent, parent == "11"));
        expect_parent_update(&h, id, Some(parent), Value::Null);
        expect_parent_read(&h, id, issue_with_parent(id, kind, Some(parent)));
    }
    assert_eq!(
        run(&mut h, &["promote", "tk-1", "--children"]),
        Exit::Ok,
        "{}",
        h.err()
    );
    assert_eq!(mutation_count(&conn).unwrap(), 4);
    for seq in 1..=4 {
        assert_eq!(state_of(&conn, seq).unwrap(), MutationState::Applied);
    }
    h.runner.assert_all_consumed();
}

#[test]
fn preflight_refusal_leaves_promotion_and_readopt_untouched() {
    for subtask in [false, true] {
        let store = TmpStore::new("repo");
        let conn = jira_store(&store);
        seed_issue(&conn, "20", ItemClass::Ticket, ItemStatus::Done);
        let dir = cwd();
        let mut h = Harness::new(&dir, &store);
        let mut add = vec!["add", "-m", "Local Container"];
        if subtask {
            add.push("--epic");
        }
        run_local(&mut h, &store, &add);
        run_local(&mut h, &store, &["update", "PROJ-20", "--parent", "tk-1"]);
        expect_start(&h, &store);
        expect_get(
            &h,
            "20",
            false,
            issue_with_parent(
                "20",
                if subtask { "Sub-task" } else { "Task" },
                subtask.then_some("99"),
            ),
        );
        assert_eq!(run(&mut h, &["promote", "tk-1"]), Exit::Failure);
        assert!(
            h.err().contains("cannot attach PROJ-20 to tk-1 in Jira"),
            "{}",
            h.err()
        );
        assert_eq!(mutation_count(&conn).unwrap(), 0);
        h.runner.assert_all_consumed();
    }
    for detach_child in [false, true] {
        let store = TmpStore::new("repo");
        let conn = jira_store(&store);
        seed_issue(&conn, "20", ItemClass::Ticket, ItemStatus::Done);
        seed_issue(&conn, "21", ItemClass::Ticket, ItemStatus::Done);
        let dir = cwd();
        let mut h = Harness::new(&dir, &store);
        run_local(&mut h, &store, &["detach", "PROJ-20"]);
        let (ticket, parent, ticket_id, parent_id) = if detach_child {
            ("tk-1", "PROJ-21", "20", "21")
        } else {
            ("PROJ-21", "tk-1", "21", "20")
        };
        run_local(&mut h, &store, &["update", ticket, "--parent", parent]);
        expect_start(&h, &store);
        expect_get(&h, "PROJ-20", false, issue("20", false));
        expect_get(&h, ticket_id, false, issue(ticket_id, false));
        expect_get(&h, parent_id, false, issue(parent_id, false));
        assert_eq!(run(&mut h, &["adopt", "PROJ-20"]), Exit::Failure);
        assert!(
            h.err().contains("can only attach to an Epic"),
            "{}",
            h.err()
        );
        assert_eq!(mutation_count(&conn).unwrap(), 0);
        assert_eq!(field(&conn, "20", "origin").as_deref(), Some("local"));
        h.runner.assert_all_consumed();
    }
}

fn run_local(h: &mut Harness<'_>, store: &TmpStore, args: &[&str]) {
    expect_git(h, store);
    assert_eq!(run(h, args), Exit::Ok, "{args:?}: {}", h.err());
}

fn issue_with_parent(id: &str, name: &str, parent: Option<&str>) -> Value {
    let mut record = issue(id, name == "Epic");
    if name == "Sub-task" {
        record["issuetype"] = json!({"name":name,"hierarchyLevel":-1,"subtask":true});
    } else {
        record["issuetype"]["name"] = json!(name);
    }
    record["parent"] = parent.map_or(Value::Null, issue_ref);
    record
}

fn expect_parent_read(h: &Harness<'_>, id: &str, record: Value) {
    expect_workitem(
        h,
        &["get", id, "--fields", PARENT_FIELDS],
        envelope(
            "get",
            json!({"issueIdOrKey":id}),
            json!({}),
            json!([record]),
        ),
        0,
    );
}

fn expect_parent_update(h: &Harness<'_>, id: &str, parent: Option<&str>, reply: Value) {
    let fields = json!({"parent": parent.map(|id| json!({"id":id}))}).to_string();
    expect_workitem(
        h,
        &["update", "--id", id, "--fields-json", &fields],
        reply,
        0,
    );
}

fn expect_project_issue_types(h: &Harness<'_>) {
    let issue_types = [("10000", "Epic", 1), ("10001", "Task", 0)].map(|(id, name, level)| {
        json!({
            "id": id,
            "self": format!("https://{SITE}/rest/api/3/issuetype/{id}"),
            "name": name,
            "hierarchyLevel": level,
            "subtask": false,
        })
    });
    let reply = json!({
        "apiVersion": "v2",
        "command": "jira.space.issue-types",
        "request": {"idOrKey": "PROJ", "site": SITE},
        "meta": {"sourceMode": "native"},
        "data": {"space": {"key": "PROJ"}, "issueTypes": issue_types},
    });
    h.runner.expect_exact(
        &[
            "twg",
            "jira",
            "space",
            "issue-types",
            "--id-or-key",
            "PROJ",
            "--site",
            SITE,
            "-o",
            "json",
            "--output-summary",
            "none",
            "--api-version",
            "v2",
        ],
        output(reply, 0),
    );
}

fn expect_create(h: &Harness<'_>, id: &str, epic: bool, summary: &str) {
    expect_project_issue_types(h);
    let type_id = if epic { "10000" } else { "10001" };
    let fields = json!({"description":{"type":"doc","version":1,"content":[]}});
    expect_workitem(
        h,
        &[
            "create",
            "--space",
            "PROJ",
            "--type",
            type_id,
            &format!("--summary={summary}"),
            "--fields-json",
            &fields.to_string(),
            "--yes",
        ],
        envelope(
            "create",
            json!({"input": {
                "site": SITE,
                "projectRef": "PROJ",
                "issueTypeRef": type_id,
                "summary": summary,
                "extraFields": fields,
            }}),
            json!({}),
            json!({
                "success": true,
                "issue": {"id": id, "key": format!("PROJ-{id}"), "self": format!("https://{SITE}/rest/api/3/issue/{id}")},
            }),
        ),
        0,
    );
}
