// Copyright 2025 The Jujutsu Authors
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

use std::collections::HashSet;

use clap_complete::ArgValueCompleter;
use futures::TryStreamExt as _;
use jj_lib::backend::CommitId;
use jj_lib::backend::Signature;
use jj_lib::backend::Timestamp;
use jj_lib::commit::Commit;
use jj_lib::object_id::ObjectId as _;
use jj_lib::settings::SignBehavior;
use jj_lib::time_util::parse_datetime;
use tracing::instrument;

use crate::cli_util::CommandHelper;
use crate::cli_util::RevisionArg;
use crate::cli_util::WorkspaceCommandHelper;
use crate::cli_util::print_updated_commits;
use crate::command_error::CommandError;
use crate::complete;
use crate::description_util::join_message_paragraphs;
use crate::text_util::parse_author;
use crate::ui::Ui;

/// Modify the metadata of a revision without changing its content
///
/// Whenever any metadata is updated, the committer name, email, and timestamp
/// are also updated for all rebased commits. The name and email may come from
/// the `JJ_USER` and `JJ_EMAIL` environment variables, as well as by passing
/// `--config user.name` and `--config user.email`.
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct MetaeditArgs {
    /// The revision(s) to modify (default: @) [aliases: -r]
    #[arg(value_name = "REVSETS")]
    #[arg(add = ArgValueCompleter::new(complete::revset_expression_mutable))]
    revisions_pos: Vec<RevisionArg>,

    #[arg(short = 'r', hide = true, value_name = "REVSETS")]
    #[arg(add = ArgValueCompleter::new(complete::revset_expression_mutable))]
    revisions_opt: Vec<RevisionArg>,

    #[command(flatten)]
    edit_args: CommitEditArgs,
}

#[derive(clap::Args, Clone, Debug, Default)]
struct CommitEditArgs {
    /// Generate a new change-id
    ///
    /// This generates a new change-id for the revision.
    #[arg(long)]
    update_change_id: bool,

    /// Update the change description
    ///
    /// This updates the change description, without opening the editor.
    ///
    /// Use `jj describe` if you want to use an editor.
    #[arg(long = "message", short, value_name = "MESSAGE")]
    message_paragraphs: Option<Vec<String>>,

    /// Update the author timestamp
    ///
    /// This updates the author date to the current time, without modifying the
    /// author.
    #[arg(long)]
    update_author_timestamp: bool,

    /// Update the author to the configured user
    ///
    /// This updates the author name and email. The author timestamp is
    /// not modified – use --update-author-timestamp to update the author
    /// timestamp.
    ///
    /// You can use it in combination with the JJ_USER and JJ_EMAIL
    /// environment variables to set a different author:
    ///
    /// $ JJ_USER='Foo Bar' JJ_EMAIL=foo@example.com jj metaedit --update-author
    #[arg(long)]
    update_author: bool,

    /// Set author to the provided string
    ///
    /// This changes author name and email while retaining author
    /// timestamp for non-discardable commits.
    ///
    /// ```shell
    /// $ jj metaedit --author "Foo Bar <foo@example.com>"
    /// ```
    #[arg(
        long,
        conflicts_with = "update_author",
        value_parser = parse_author
    )]
    author: Option<(String, String)>,

    /// Set the author date to the given date
    ///
    /// The date can either be human readable
    /// ([RFC2822], eg 'Sun, 23 Jan 2000 01:23:45 PST')
    /// or a time stamp ([RFC3339], eg '2000-01-23T01:23:45-08:00').
    ///
    /// [RFC2822]: https://datatracker.ietf.org/doc/html/rfc2822
    ///
    /// [RFC3339]: https://datatracker.ietf.org/doc/html/rfc3339
    #[arg(
        long,
        conflicts_with = "update_author_timestamp",
        value_parser = parse_datetime
    )]
    author_timestamp: Option<Timestamp>,

    /// Set both the author and committer dates to the given date
    ///
    /// This is equivalent to setting `--author-timestamp` and
    /// `--committer-timestamp` to the same value.
    #[arg(
        long,
        conflicts_with_all = [
            "author_timestamp",
            "update_author_timestamp",
            "committer_timestamp"
        ],
        value_parser = parse_datetime
    )]
    timestamp: Option<Timestamp>,

    /// Set the committer date to the given date
    ///
    /// The date can either be human readable
    /// ([RFC2822], eg 'Sun, 23 Jan 2000 01:23:45 PST')
    /// or a time stamp ([RFC3339], eg '2000-01-23T01:23:45-08:00').
    ///
    /// [RFC2822]: https://datatracker.ietf.org/doc/html/rfc2822
    ///
    /// [RFC3339]: https://datatracker.ietf.org/doc/html/rfc3339
    #[arg(long, value_parser = parse_datetime)]
    committer_timestamp: Option<Timestamp>,

    /// Rewrite the commit, even if no other metadata changed
    ///
    /// This updates the committer timestamp to the current time, as well as the
    /// committer name and email.
    ///
    /// Even if this option is not passed, the committer name, email, and
    /// timestamp will be updated if other metadata is updated. This option
    /// just forces every commit to be rewritten whether or not there are other
    /// changes.
    ///
    /// You can use it in combination with the `JJ_USER` and `JJ_EMAIL`
    /// environment variables to set a different committer:
    ///
    /// $ JJ_USER='Foo Bar' JJ_EMAIL=foo@example.com jj metaedit --force-rewrite
    #[arg(long)]
    force_rewrite: bool,
}

#[derive(Clone, Copy)]
enum EditMode {
    Metaedit,
    Redate { sign: bool },
}

#[instrument(skip_all)]
pub(crate) async fn cmd_metaedit(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &MetaeditArgs,
) -> Result<(), CommandError> {
    let mut workspace_command = command.workspace_helper(ui).await?;

    let target_expr = if !args.revisions_pos.is_empty() || !args.revisions_opt.is_empty() {
        workspace_command
            .parse_union_revsets(ui, &[&*args.revisions_pos, &*args.revisions_opt].concat())?
    } else {
        workspace_command.parse_revset(ui, &RevisionArg::AT)?
    }
    .resolve()
    .await?;
    workspace_command
        .check_rewritable_expr(&target_expr)
        .await?;
    let commit_ids: Vec<_> = target_expr
        .evaluate(workspace_command.repo().as_ref())?
        .stream()
        .try_collect()
        .await?;
    if commit_ids.is_empty() {
        writeln!(ui.status(), "No revisions to modify.")?;
        return Ok(());
    }

    edit_commits(
        ui,
        &mut workspace_command,
        commit_ids,
        &args.edit_args,
        EditMode::Metaedit,
    )
    .await
}

pub(super) async fn redate_commits(
    ui: &mut Ui,
    workspace_command: &mut WorkspaceCommandHelper,
    commit_ids: Vec<CommitId>,
    timestamp: Timestamp,
    sign: bool,
) -> Result<(), CommandError> {
    let args = CommitEditArgs {
        timestamp: Some(timestamp),
        ..Default::default()
    };
    edit_commits(
        ui,
        workspace_command,
        commit_ids,
        &args,
        EditMode::Redate { sign },
    )
    .await
}

async fn edit_commits(
    ui: &Ui,
    workspace_command: &mut WorkspaceCommandHelper,
    commit_ids: Vec<CommitId>,
    args: &CommitEditArgs,
    mode: EditMode,
) -> Result<(), CommandError> {
    let mut tx = workspace_command.start_transaction();
    let action = match mode {
        EditMode::Metaedit => "edit commit metadata for",
        EditMode::Redate { .. } => "redate",
    };
    let tx_description = match commit_ids.as_slice() {
        [] => unreachable!(),
        [commit] => format!("{action} commit {}", commit.hex()),
        [first, rest @ ..] => format!("{action} commit {} and {} more", first.hex(), rest.len()),
    };

    let new_description = args
        .message_paragraphs
        .as_deref()
        .map(join_message_paragraphs);

    let mut num_reparented = 0;
    let commit_ids_set: HashSet<_> = commit_ids.iter().cloned().collect();
    let mut modified: Vec<Commit> = Vec::new();
    // Even though `MutableRepo::rewrite_commit` and
    // `MutableRepo::rebase_descendants` can handle rewriting of a commit even
    // if it is a descendant of another commit being rewritten, using
    // `MutableRepo::transform_descendants` prevents us from rewriting the same
    // commit multiple times, and adding additional entries in the predecessor
    // chain.
    tx.repo_mut()
        .transform_descendants(commit_ids, async |rewriter| {
            if !commit_ids_set.contains(rewriter.old_commit().id()) {
                if rewriter.parents_changed() {
                    let builder = match mode {
                        EditMode::Metaedit => rewriter.reparent().await,
                        EditMode::Redate { .. } => rewriter.reparent_preserving_metadata().await,
                    };
                    builder.write().await?;
                    num_reparented += 1;
                }
                return Ok(());
            }

            let mut rewrite = args.force_rewrite || rewriter.parents_changed();
            if matches!(mode, EditMode::Redate { sign: true }) {
                rewrite |= !rewriter.old_commit().is_signed();
            }
            let old = rewriter.old_commit().store_commit().clone();
            let mut builder = rewriter.reparent().await;
            let author = builder.author();
            let (name, email) = if let Some((name, email)) = &args.author {
                (name, email)
            } else if args.update_author {
                (&builder.committer().name, &builder.committer().email)
            } else {
                (&author.name, &author.email)
            };
            let author_timestamp = args.timestamp.or(args.author_timestamp).or_else(|| {
                args.update_author_timestamp
                    .then(|| builder.committer().timestamp)
            });
            // The builder fills unset identities and refreshes discardable
            // commits' dates. Only count an explicitly requested date change
            rewrite |= name != &old.author.name || email != &old.author.email;
            rewrite |= author_timestamp.is_some_and(|timestamp| timestamp != old.author.timestamp);
            let timestamp = author_timestamp.unwrap_or(author.timestamp);
            if name != &author.name || email != &author.email || timestamp != author.timestamp {
                let author = Signature {
                    name: name.clone(),
                    email: email.clone(),
                    timestamp,
                };
                builder = builder.set_author(author);
            }

            if let Some(timestamp) = args.timestamp.or(args.committer_timestamp) {
                rewrite |= timestamp != old.committer.timestamp;
                let mut committer = builder.committer().clone();
                committer.timestamp = timestamp;
                builder = builder.set_committer(committer);
            }
            if let Some(description) = &new_description
                && description != builder.description()
            {
                builder = builder.set_description(description);
                rewrite = true;
            }
            if args.update_change_id {
                builder = builder.generate_new_change_id();
                rewrite = true;
            }
            if let EditMode::Redate { sign } = mode {
                builder = builder.set_sign_behavior(if sign {
                    SignBehavior::Force
                } else {
                    SignBehavior::Keep
                });
            }
            if rewrite {
                modified.push(builder.write().await?);
            }
            Ok(())
        })
        .await?;
    if !modified.is_empty() {
        writeln!(ui.status(), "Modified {} commits:", modified.len())?;
        if let Some(mut formatter) = ui.status_formatter() {
            print_updated_commits(formatter.as_mut(), &tx.commit_summary_template(), &modified)?;
        }
    }
    if num_reparented > 0 {
        writeln!(ui.status(), "Rebased {num_reparented} descendant commits.")?;
    }
    tx.finish(ui, tx_description).await?;
    Ok(())
}
