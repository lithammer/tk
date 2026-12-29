use super::*;
use crate::store::testing::{insert_dependency, seed_mutation};

const ADD_LINK: &[&str] = &[
    "link",
    "workitem",
    "--id",
    "2",
    "--target-id",
    "1",
    "--link-type-id",
    "10000",
];
const REMOVE_LINK: &[&str] = &["unlink", "workitem", "--link-id", "12001"];

#[test]
fn unblock_deletes_only_the_directed_blocks_link() {
    let store = TmpStore::new("repo");
    let conn = jira_store(&store);
    seed_pair(&conn, ItemStatus::Open);
    insert_dependency(&conn, "2", "1").unwrap();
    let dir = cwd();
    let mut h = Harness::new(&dir, &store);

    let edge = jira_block_link(issue_ref("2"));
    let link_type = &edge["type"];
    let reverse = reverse_link(issue_ref("2"));
    let related = json!({
        "id":"12003",
        "type":{"id":"10003","name":"Relates","inward":"relates to","outward":"relates to"},
        "inwardIssue":issue_ref("2")
    });

    expect_git(&h, &store);
    assert_eq!(run(&mut h, &["unblock", "PROJ-1", "PROJ-2"]), Exit::Ok);
    assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Pending);
    expect_start(&h, &store);
    expect_pair_pull(&h, std::slice::from_ref(&edge));
    expect_link_types(&h, vec![link_type.clone()]);
    expect_dependency_read(
        &h,
        link_type,
        issue("2", false),
        blocked_with_links(&[reverse.clone(), related.clone(), edge.clone()]),
    );
    expect_workitem(&h, REMOVE_LINK, Value::Null, 0);
    expect_link_read(&h, blocked_with_links(&[reverse, related]));

    assert_eq!(run(&mut h, &["sync"]), Exit::Ok, "{}", h.err());
    assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Applied);
    assert_eq!(dependency_count(&conn), 0);
    h.runner.assert_all_consumed();
}

#[test]
fn pull_checks_blocks_taxonomy_before_refreshing_dependencies() {
    let mut edge = jira_block_link(issue_ref("2"));
    edge["type"]["inward"] = json!("Blocked by");
    let blocks = edge["type"].clone();
    let alternative = json!({
        "id":"10001","name":"Blocking","inward":"is blocked by","outward":"blocks"
    });
    let mut unclear = blocks.clone();
    unclear["inward"] = json!("is prevented by");
    for (catalog, refusal) in [
        (vec![blocks.clone()], None),
        (
            vec![blocks.clone(), alternative.clone()],
            Some("reports 2 candidates"),
        ),
        (vec![alternative], Some("disagrees with the Blocks catalog")),
        (
            vec![unclear],
            Some("Blocks link type has unclear direction"),
        ),
    ] {
        let store = TmpStore::new("repo");
        let conn = jira_store(&store);
        seed_pair(&conn, ItemStatus::Open);
        insert_dependency(&conn, "2", "1").unwrap();
        let dir = cwd();
        let mut h = Harness::new(&dir, &store);
        expect_start(&h, &store);
        expect_pair_pull(&h, std::slice::from_ref(&edge));
        expect_link_types(&h, catalog);

        if let Some(diagnostic) = refusal {
            sync_fails(&mut h, diagnostic);
            assert_stored_content(&conn, "1");
        } else {
            assert_eq!(run(&mut h, &["sync"]), Exit::Ok, "{}", h.err());
            assert_eq!(
                field(&conn, "1", "title").as_deref(),
                Some("Remote title 1")
            );
        }
        assert_eq!(
            dependency_count(&conn),
            1,
            "Pull dropped the existing Dependency"
        );
        h.runner.assert_all_consumed();
    }
}

#[test]
fn reverse_link_exposes_a_moved_blocker_before_apply() {
    for command in ["block", "unblock"] {
        let store = TmpStore::new("repo");
        let conn = jira_store(&store);
        seed_pair(&conn, ItemStatus::Open);
        if command == "unblock" {
            insert_dependency(&conn, "2", "1").unwrap();
        }
        let dir = cwd();
        let mut h = Harness::new(&dir, &store);
        expect_git(&h, &store);
        assert_eq!(run(&mut h, &[command, "PROJ-1", "PROJ-2"]), Exit::Ok);
        assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Pending);

        let moved = reverse_link(json!({"id":"2","key":"OTHER-2"}));
        expect_start(&h, &store);
        expect_pair_pull(&h, &[]);
        expect_dependency_read(
            &h,
            &moved["type"],
            issue("2", false),
            blocked_with_links(std::slice::from_ref(&moved)),
        );

        assert_eq!(run(&mut h, &["sync"]), Exit::Failure, "{}", h.err());
        assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Failed);
        assert_log_contains(&mut h, &store, "PROJ-2: Jira returned OTHER-2");
        h.runner.assert_all_consumed();
    }
}

#[test]
fn lost_link_reply_preserves_mutation_state_until_read_back() {
    for (edit, write) in [
        (MutationType::AddDependency, ADD_LINK),
        (MutationType::RemoveDependency, REMOVE_LINK),
    ] {
        for prior in [MutationState::Pending, MutationState::Failed] {
            let store = TmpStore::new("repo");
            let conn = jira_store(&store);
            seed_pair(&conn, ItemStatus::Done);
            seed_mutation(
                &conn,
                1,
                prior,
                FixtureMutation {
                    payload_json: r#"{"blocking_id":"2"}"#,
                    ..FixtureMutation::new(edit, "1")
                },
            );
            let dir = cwd();
            let mut h = Harness::new(&dir, &store);
            let edge = jira_block_link(issue_ref("2"));
            let link_type = &edge["type"];
            let add = edit == MutationType::AddDependency;
            let mut blocker = issue("2", false);
            blocker["status"] = json!({"statusCategory":{"key":"done"}});
            let mut before = done_issue();
            if !add {
                before["issuelinks"] = json!([edge]);
            }

            expect_start(&h, &store);
            expect_dependency_read(&h, link_type, blocker.clone(), before);
            h.runner
                .expect_exact_error(&workitem_argv(write), ProcError::OutcomeUnobserved);
            let mut unreadable = done_issue();
            unreadable.as_object_mut().unwrap().remove("issuelinks");
            expect_link_read(&h, unreadable);
            sync_fails(&mut h, "could not confirm the Jira Dependency change");
            assert_eq!(state_of(&conn, 1).unwrap(), prior, "{edit}");
            if prior == MutationState::Failed {
                assert_log_contains(&mut h, &store, "prior");
            }

            blocker.as_object_mut().unwrap().remove("description");
            let mut after = done_issue();
            after["description"] = json!({"type":"doc","version":1,"content":[{"type":"panel"}]});
            if add {
                after["issuelinks"] = json!([edge]);
            }
            expect_start(&h, &store);
            expect_dependency_read(&h, link_type, blocker, after);

            assert_eq!(run(&mut h, &["sync"]), Exit::Ok, "{}", h.err());
            assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Applied);
            h.runner.assert_all_consumed();
        }
    }
}

#[test]
fn promotion_checks_blocks_capability_before_creating_an_issue() {
    let store = TmpStore::new("repo");
    let conn = jira_store(&store);
    seed_issue(&conn, "2", ItemClass::Ticket, ItemStatus::Open);
    let dir = cwd();
    let mut h = Harness::new(&dir, &store);
    expect_git(&h, &store);
    assert_eq!(run(&mut h, &["add", "-m", "Local work"]), Exit::Ok);
    expect_git(&h, &store);
    assert_eq!(run(&mut h, &["block", "tk-1", "PROJ-2"]), Exit::Ok);
    assert_eq!(dependency_count(&conn), 1);
    expect_start(&h, &store);
    expect_link_types(&h, vec![]);

    assert_eq!(run(&mut h, &["promote", "tk-1"]), Exit::Failure);
    assert!(
        h.err().contains("Jira needs exactly one Blocks link type"),
        "{}",
        h.err()
    );
    assert_eq!(mutation_count(&conn).unwrap(), 0);
    assert_eq!(item_count(&conn).unwrap(), 2);
    h.runner.assert_all_consumed();
}

fn seed_pair(conn: &Connection, status: ItemStatus) {
    seed_issue(conn, "1", ItemClass::Ticket, status);
    seed_issue(conn, "2", ItemClass::Ticket, status);
}

fn dependency_count(conn: &Connection) -> i64 {
    conn.query_row("select count(*) from dependencies", [], |row| row.get(0))
        .unwrap()
}

fn reverse_link(outward: Value) -> Value {
    let mut link = jira_block_link(Value::Null);
    link.as_object_mut().unwrap().remove("inwardIssue");
    link["id"] = json!("12002");
    link["outwardIssue"] = outward;
    link
}

fn blocked_with_links(links: &[Value]) -> Value {
    let mut blocked = issue("1", false);
    blocked["issuelinks"] = json!(links);
    blocked
}

fn expect_pair_pull(h: &Harness<'_>, links: &[Value]) {
    let ids = ["1", "2"];
    expect_bulk(
        h,
        &ids,
        batch(&ids, vec![blocked_with_links(links), issue("2", false)]),
        0,
    );
}

fn expect_dependency_read(h: &Harness<'_>, link_type: &Value, blocker: Value, blocked: Value) {
    expect_link_types(h, vec![link_type.clone()]);
    expect_get(h, "2", false, blocker);
    expect_link_read(h, blocked);
}

fn expect_link_read(h: &Harness<'_>, blocked: Value) {
    expect_workitem(
        h,
        &[
            "get",
            "1",
            "--fields",
            "summary,description,issuetype,status,project,issuelinks",
        ],
        envelope(
            "get",
            json!({"issueIdOrKey":"1"}),
            json!({}),
            json!([blocked]),
        ),
        0,
    );
}
