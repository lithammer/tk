//! Open the Backend Adapter for the configured Remote.

use std::path::Path;

use rusqlite::Connection;
use thiserror::Error;

use super::adapter::Adapter;
use super::github::GithubAdapter;
use super::jira::JiraAdapter;
use crate::proc::ProcRunner;
use crate::store::sync::{ReadRemoteError, RemoteConfig, configured_remote};

#[derive(Debug, Error)]
pub enum OpenError {
    #[error(transparent)]
    Remote(#[from] ReadRemoteError),
    #[error("Jira sync is unavailable in this build")]
    SyncUnavailable,
}

pub fn open_configured<'a>(
    conn: &Connection,
    runner: &'a dyn ProcRunner,
    cwd: &'a Path,
) -> Result<Option<Box<dyn Adapter + 'a>>, OpenError> {
    Ok(configured_remote(conn)?.map(|config| adapter(config, runner, cwd)))
}

/// Refuse adoption-only Adapters before the caller drains the Mutation Log.
pub fn open_configured_for_sync<'a>(
    conn: &Connection,
    runner: &'a dyn ProcRunner,
    cwd: &'a Path,
) -> Result<Option<Box<dyn Adapter + 'a>>, OpenError> {
    match configured_remote(conn)? {
        Some(RemoteConfig::Jira(_)) => Err(OpenError::SyncUnavailable),
        config => Ok(config.map(|config| adapter(config, runner, cwd))),
    }
}

fn adapter<'a>(
    config: RemoteConfig,
    runner: &'a dyn ProcRunner,
    cwd: &'a Path,
) -> Box<dyn Adapter + 'a> {
    match config {
        RemoteConfig::Github => Box::new(GithubAdapter::new(runner, cwd)),
        RemoteConfig::Jira(config) => Box::new(JiraAdapter::new(config, runner, cwd)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proc::FakeRunner;
    use crate::store::migrations;
    use crate::store::testing::{FixtureRemote, insert_fixture_remote};
    use rusqlite::Connection;

    fn open_seeded() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("pragma foreign_keys = on").unwrap();
        migrations::apply_all(&mut conn, "2026-05-09T00:00:00.000Z").unwrap();
        conn
    }

    #[test]
    fn returns_none_when_no_remote_configured() {
        let conn = open_seeded();
        let runner = FakeRunner::new();
        assert!(
            open_configured(&conn, &runner, Path::new("/tmp"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn github_remote_returns_an_adapter() {
        let conn = open_seeded();
        insert_fixture_remote(
            &conn,
            FixtureRemote {
                backend_kind: "github",
                config_json: "{}",
                ..FixtureRemote::default()
            },
        )
        .unwrap();
        let runner = FakeRunner::new();
        assert!(matches!(
            open_configured(&conn, &runner, Path::new("/tmp")),
            Ok(Some(_))
        ));
    }

    #[test]
    fn invalid_stored_jira_config_refuses_to_open() {
        let conn = open_seeded();
        insert_fixture_remote(
            &conn,
            FixtureRemote {
                backend_kind: "jira",
                config_json: r#"{"site":"example.atlassian.net","project":"PROJ"}"#,
                ..FixtureRemote::default()
            },
        )
        .unwrap();
        let runner = FakeRunner::new();
        assert!(matches!(
            open_configured(&conn, &runner, Path::new("/tmp")),
            Err(OpenError::Remote(ReadRemoteError::InvalidConfig(_)))
        ));
    }
}
