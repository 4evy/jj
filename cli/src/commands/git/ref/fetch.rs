// Copyright 2026 The Jujutsu Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use clap_complete::ArgValueCandidates;
use itertools::Itertools as _;
use jj_lib::git;
use jj_lib::git::GitSettings;
use jj_lib::git::import_commit;
use jj_lib::ref_name::RemoteNameBuf;
use jj_lib::repo::Repo as _;

use crate::cli_util::CommandHelper;
use crate::command_error::CommandError;
use crate::complete;
use crate::git_util::GitSubprocessUi;
use crate::git_util::RemoteAction;
use crate::ui::Ui;

/// Fetch raw refs or full commit IDs from a Git remote
///
/// Each source can be a fully qualified remote ref such as GitHub's
/// `refs/pull/123/head`, or a full Git commit ID.
#[derive(clap::Args, Clone, Debug)]
pub struct GitRefFetchArgs {
    /// The remote to fetch from (only named remotes are supported)
    ///
    /// By default, this uses the `git.fetch` setting when it matches exactly
    /// one remote. If that is not configured, the only remote or the remote
    /// named "origin" is used.
    #[arg(
        long = "remote",
        value_name = "REMOTE",
        add = ArgValueCandidates::new(complete::git_remotes),
    )]
    remote: Option<RemoteNameBuf>,
    /// The remote refs or full Git commit IDs to fetch
    #[arg(value_name = "REF", num_args = 1.., required = true)]
    sources: Vec<String>,
}

#[tracing::instrument(skip(ui, command))]
pub async fn cmd_git_ref_fetch(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &GitRefFetchArgs,
) -> Result<(), CommandError> {
    let mut workspace_command = command.workspace_helper(ui).await?;
    let default_remote;
    let remote_name = if let Some(remote) = &args.remote {
        remote
    } else {
        default_remote = RemoteAction::Fetch.single_default(ui, &workspace_command)?;
        &default_remote
    };
    let mut tx = workspace_command.start_transaction();
    let git_settings = GitSettings::from_settings(tx.settings())?;
    let sources = args.sources.iter().map(String::as_str).collect_vec();
    let mut callback = GitSubprocessUi::new(ui);
    let commit_ids = git::fetch_commits(
        tx.repo().store(),
        git_settings.to_subprocess_options(),
        remote_name.as_ref(),
        &sources,
        &mut callback,
        None,
    )?;

    for (source, commit_id) in sources.into_iter().zip(commit_ids) {
        let commit = import_commit(tx.repo_mut(), commit_id).await?;
        if let Some(mut formatter) = ui.status_formatter() {
            write!(formatter, "Fetched {source} as ")?;
            tx.write_commit_summary(formatter.as_mut(), &commit)?;
            writeln!(formatter)?;
        }
    }

    tx.finish(
        ui,
        format!(
            "fetch refs or commit IDs {} from git remote {}",
            args.sources.iter().join(", "),
            remote_name.as_symbol()
        ),
    )
    .await?;
    Ok(())
}
