//! Use the same CLI parser, directory locking, confirmation and durable
//! mailbox as a local operator. The caller owns a throwaway service root.

use super::{Plan, Result};
use crate::cli::{AdminAction, Cli, Command};
use clap::Parser as _;
use serde_json::Value;
use std::{fs::DirBuilder, os::unix::fs::DirBuilderExt as _, path::Path};

pub(in crate::onion_rollover) struct Control {
    pub(in crate::onion_rollover) plan: Plan,
    plane: &'static str,
    service: String,
}

impl Control {
    pub(in crate::onion_rollover) fn new(
        root: &Path,
        plane: &'static str,
        service: &str,
        drain_ms: u64,
    ) -> Result<Self> {
        let plan = Plan {
            directory: root.join(format!("operator-{plane}")),
            state: root.join(format!("operator-{plane}-state")),
            cache: root.join(format!("operator-{plane}-cache")),
            generation: 2,
            nickname: format!("supervised-{plane}"),
            offer_lifetime_ms: 1_800_000,
            drain_ms,
        };
        for path in [&plan.directory, &plan.state, &plan.cache] {
            DirBuilder::new()
                .mode(0o700)
                .create(path)
                .map_err(|_| "private operator inventory unavailable")?;
        }
        Ok(Self {
            plan,
            plane,
            service: service.to_owned(),
        })
    }

    fn call(&self, action: &str, confirmation: Option<&str>) -> Result<Value> {
        let mut argv = vec![
            "harw",
            "admin",
            "onion-rollover",
            "--plane",
            self.plane,
            "--service",
            &self.service,
            "--directory",
            self.plan
                .directory
                .to_str()
                .ok_or("test root is not UTF-8")?,
            action,
        ];
        if let Some(token) = confirmation {
            argv.extend(["--confirm", token]);
        }
        let cli = Cli::try_parse_from(argv).map_err(|_| "operator CLI parse failed")?;
        let Some(Command::Admin {
            action: AdminAction::OnionRollover { options },
        }) = cli.command
        else {
            return Err("rollover operation did not resolve");
        };
        options.execute()
    }

    pub(in crate::onion_rollover) fn status(&self) -> Result<Value> {
        self.call("status", None)
    }

    pub(in crate::onion_rollover) fn confirm(&self, action: &str) -> Result<Value> {
        let preview = self.call(action, None)?;
        assert_eq!(preview["request_saved"], false);
        let token = preview["review"].as_str().ok_or("review missing")?;
        let applied = self.call(action, Some(token))?;
        assert_eq!(applied["request_saved"], true);
        assert!(self.call(action, Some(token)).is_err());
        Ok(applied)
    }

    pub(in crate::onion_rollover) fn prepare(&self) -> Result<()> {
        let status = self.call("preview", None)?;
        assert_eq!(status["operator_online"], true);
        assert_eq!(status["phase"], "ready");
        assert_eq!(status["generation"], 1);
        assert_eq!(status["planned_generation"], 2);
        let stale = self.call("prepare", None)?;
        assert_eq!(self.confirm("pause")?["paused"], true);
        assert!(self.call("prepare", None).is_err());
        assert_eq!(self.confirm("resume")?["paused"], false);
        assert!(self.call("prepare", stale["review"].as_str()).is_err());
        assert!(
            std::fs::read_dir(&self.plan.state)
                .map_err(|_| "missing candidate directory")?
                .next()
                .is_none()
        );
        assert_eq!(self.confirm("prepare")?["phase"], "scheduled");
        Ok(())
    }

    pub(in crate::onion_rollover) fn request_commit(&self) -> Result<()> {
        let status = self.status()?;
        assert_eq!(status["phase"], "offered");
        assert_eq!(status["staged"], 0);
        assert_eq!(status["confirmed"], 0);
        assert_eq!(self.confirm("commit")?["commit_requested"], true);
        // Pausing revokes consent without extending the signed offer.
        let paused = self.confirm("pause")?;
        assert_eq!(paused["commit_requested"], false);
        assert!(self.call("commit", None).is_err());
        assert_eq!(
            self.confirm("resume")?["offer_expires_ms"],
            status["offer_expires_ms"]
        );
        assert_eq!(self.confirm("commit")?["commit_requested"], true);
        Ok(())
    }

    pub(in crate::onion_rollover) fn retired(&self) -> Result<()> {
        let status = self.status()?;
        assert_eq!(status["phase"], "retired");
        assert_eq!(status["generation"], 2);
        assert_eq!(status["confirmed"], status["required"]);
        assert_eq!(status["forced_retirement"], false);
        assert!(self.call("abort", None).is_err());
        assert!(self.call("prepare", None).is_err());
        Ok(())
    }
}
