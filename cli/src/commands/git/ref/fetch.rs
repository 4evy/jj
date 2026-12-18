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

use std::num::NonZeroU32;

use clap_complete::ArgValueCandidates;
use gix::remote::fetch::Shallow;
use itertools::Itertools as _;
use jj_lib::git;
use jj_lib::git::GitFetchContext;
use jj_lib::git::GitFetchSource;
use jj_lib::git::GitSubprocessOptions;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::RemoteNameBuf;
use jj_lib::repo::Repo as _;

use super::qualify_git_ref_name;
use crate::cli_util::CommandHelper;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::complete;
use crate::git_util::GitSubprocessUi;
use crate::git_util::RemoteAction;
use crate::revset_util::parse_bookmark_name;
use crate::ui::Ui;

/// Fetch refs or commits from a Git remote
///
/// A source can be a fully qualified remote ref such as GitHub's
/// `refs/pull/123/head`, a ref pattern containing one `*`, or a full Git commit
/// ID.
#[derive(clap::Args, Clone, Debug)]
#[command(group(clap::ArgGroup::new("working_copy").multiple(false)))]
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

    /// Refs, ref patterns, or full Git commit IDs to fetch
    ///
    /// Ref names may be fully qualified (`refs/pull/123/head`) or omit the
    /// leading `refs/` (`pull/123/head`). A ref pattern may contain one `*`.
    #[arg(value_name = "REF", num_args = 1.., required = true)]
    sources: Vec<String>,

    /// Create and edit a new empty commit on the fetched ref
    #[arg(long, group = "working_copy")]
    new: bool,

    /// Edit the fetched commit directly
    #[arg(long, group = "working_copy")]
    edit: bool,

    /// Set a local bookmark to the fetched commit
    #[arg(long, value_name = "NAME", value_parser = parse_bookmark_name)]
    bookmark: Option<jj_lib::ref_name::RefNameBuf>,

    /// Allow --bookmark to move an existing local bookmark
    #[arg(long, requires = "bookmark")]
    replace: bool,

    /// Limit fetching to the specified number of commits from each target
    ///
    /// In an existing shallow repository, this defaults to the
    /// `git.fetch-depth` setting when configured.
    #[arg(long, conflicts_with = "shallow_exclude")]
    depth: Option<NonZeroU32>,

    /// Fetch the complete stack after this ref, plus one parent generation
    ///
    /// This is only supported in an existing shallow repository.
    #[arg(long, value_name = "REF", conflicts_with = "depth")]
    shallow_exclude: Option<String>,
}

fn parse_fetch_source(
    value: &str,
    object_hash: gix::hash::Kind,
) -> Result<GitFetchSource, CommandError> {
    if let Ok(object_id) = gix::ObjectId::from_hex(value.as_bytes()) {
        if object_id.kind() != object_hash {
            return Err(user_error(format!(
                "Git object ID uses {}, but this repository uses {}",
                object_id.kind(),
                object_hash
            )));
        }
        return Ok(object_id.into());
    }

    GitFetchSource::from_ref(qualify_git_ref_name(value)).map_err(|_| {
        let kind = if value.contains('*') {
            "pattern"
        } else {
            "name"
        };
        user_error(format!("Invalid Git ref {kind}: {value}"))
    })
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
    let mut fetch = GitFetchContext::new(
        workspace_command.repo().store(),
        GitSubprocessOptions::from_settings(workspace_command.settings())?,
    )?;
    let git_repo = fetch.git_repo();
    let fetch_sources = args
        .sources
        .iter()
        .map(|value| parse_fetch_source(value, git_repo.object_hash()))
        .collect::<Result<Vec<_>, _>>()?;
    let has_single_target_option = args.new || args.edit || args.bookmark.is_some();
    if has_single_target_option && !matches!(&fetch_sources[..], [source] if !source.is_pattern()) {
        return Err(user_error(
            "--new, --edit, and --bookmark require exactly one non-pattern fetch target",
        ));
    }
    let shallow = if let Some(source) = &args.shallow_exclude {
        if !git_repo
            .is_shallow()
            .map_err(git::GitFetchError::ShallowCommits)?
        {
            return Err(user_error(
                "--shallow-exclude is only supported in an existing shallow repository",
            ));
        }
        let excluded = gix::refs::PartialName::try_from(source.as_str()).map_err(|_| {
            git::GitFetchError::InvalidSource {
                fetch_source: source.clone(),
            }
        })?;
        Shallow::Exclude {
            remote_refs: vec![excluded],
            since_cutoff: None,
        }
    } else {
        super::super::get_git_fetch_depth(workspace_command.settings(), git_repo, args.depth)?
            .map_or(Shallow::NoChange, Shallow::DepthAtRemote)
    };

    let mut tx = workspace_command.start_transaction();
    let index_store = tx.repo().base_repo().index_store().clone();
    let result: Result<(), CommandError> = async {
        let targets = fetch.fetch_raw_refs(
            remote_name,
            fetch_sources,
            &mut GitSubprocessUi::new(ui),
            &shallow,
        )?;
        let commits = git::import_commits(tx.repo_mut(), targets.values()).await?;
        for ((source, id), commit) in targets.into_iter().zip(&commits) {
            if let Some(mut formatter) = ui.status_formatter() {
                write!(formatter, "Fetched {source} as ")?;
                tx.write_commit_summary(formatter.as_mut(), commit)?;
                writeln!(formatter)?;
            }
            if source.starts_with("refs/") {
                tx.repo_mut().set_fetched_git_ref_target(
                    remote_name,
                    source.as_ref(),
                    RefTarget::normal(id),
                );
            }
        }
        let commit = &commits[0];

        if let Some(bookmark_name) = &args.bookmark {
            let existing_target = tx.repo().view().get_local_bookmark(bookmark_name);
            if existing_target.is_present()
                && existing_target.as_normal() != Some(commit.id())
                && !args.replace
            {
                return Err(user_error(format!(
                    "Bookmark already exists: {name}",
                    name = bookmark_name.as_symbol()
                ))
                .hinted("Use --replace to move it to the fetched ref."));
            }
            tx.repo_mut()
                .set_local_bookmark_target(bookmark_name, RefTarget::normal(commit.id().clone()));
        }

        if args.edit {
            tx.check_rewritable([commit.id()]).await?;
            tx.edit(commit)?;
        } else if args.new {
            let new_commit = tx.check_out(commit)?;
            if let Some(mut formatter) = ui.status_formatter() {
                write!(formatter, "Created new commit ")?;
                tx.write_commit_summary(formatter.as_mut(), &new_commit)?;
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
        .await
    }
    .await;
    result.and(super::super::reinit_index_after_shallow_change(
        ui,
        index_store.as_ref(),
        fetch.shallow_boundary_changed(),
    ))
}
