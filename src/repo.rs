use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Utc};
use napi::{JsString, bindgen_prelude::*};
use napi_derive::napi;
use once_cell::sync::Lazy;

use crate::blame::{BlameHunk, BlameOptions, blame_single_line, collect_blame};
use crate::blob::{Blob, BlobParent};
use crate::branch::{Branch, BranchType};
use crate::checkout::{CheckoutOptions, build_checkout_builder};
use crate::commit::{Commit, CommitInner};
use crate::config::Config;
use crate::diff::{Diff, DiffOptions};
use crate::error::IntoNapiError;
use crate::file_modification::{
  FileModMap, FileModification, get_file_modification, get_file_modification_with_created,
  get_files_modification_with_created, time_to_date,
};
use crate::index::Index;
use crate::object::GitObject;
use crate::reference;
use crate::remote::Remote;
use crate::rev_walk::RevWalk;
use crate::signature::Signature;
use crate::status::{FileStatus, StatusOptions, build_status_opts, status_from_bits};
use crate::tag::Tag;
use crate::tree::{Tree, TreeParent};
use crate::tree_builder::{TreeBuilder, TreeBuilderParent};
use crate::util::path_to_javascript_string;
use crate::{CodeInto, GitErrorCode, Result, coded_error, disposed_error, ensure_alive};

static INIT_GIT_CONFIG: Lazy<Result<()>> = Lazy::new(|| {
  // Handle the `failed to stat '/root/.gitconfig'; class=Config (7)` Error
  #[cfg(all(
    target_os = "linux",
    target_env = "gnu",
    any(target_arch = "x86_64", target_arch = "aarch64")
  ))]
  {
    if git2::Config::find_global().is_err()
      && let Some(mut git_config_dir) = dirs::home_dir()
    {
      git_config_dir.push(".gitconfig");
      std::fs::write(&git_config_dir, "").map_err(|err| {
        Error::new(
          GitErrorCode::GenericError,
          format!("Initialize {git_config_dir:?} failed {err}"),
        )
      })?;
    }
  }
  Ok(())
});

#[napi]
pub enum RepositoryState {
  Clean,
  Merge,
  Revert,
  RevertSequence,
  CherryPick,
  CherryPickSequence,
  Bisect,
  Rebase,
  RebaseInteractive,
  RebaseMerge,
  ApplyMailbox,
  ApplyMailboxOrRebase,
}

impl From<git2::RepositoryState> for RepositoryState {
  fn from(value: git2::RepositoryState) -> Self {
    match value {
      git2::RepositoryState::ApplyMailbox => Self::ApplyMailbox,
      git2::RepositoryState::ApplyMailboxOrRebase => Self::ApplyMailboxOrRebase,
      git2::RepositoryState::Bisect => Self::Bisect,
      git2::RepositoryState::Rebase => Self::Rebase,
      git2::RepositoryState::RebaseInteractive => Self::RebaseInteractive,
      git2::RepositoryState::RebaseMerge => Self::RebaseMerge,
      git2::RepositoryState::CherryPick => Self::CherryPick,
      git2::RepositoryState::CherryPickSequence => Self::CherryPickSequence,
      git2::RepositoryState::Merge => Self::Merge,
      git2::RepositoryState::Revert => Self::Revert,
      git2::RepositoryState::RevertSequence => Self::RevertSequence,
      git2::RepositoryState::Clean => Self::Clean,
    }
  }
}

#[napi]
#[repr(u32)]
/// OR-able flags for `Repository.openExt`. Each discriminant is the real
/// libgit2 `GIT_REPOSITORY_OPEN_*` bit, so they can be combined with `|`.
pub enum RepositoryOpenFlags {
  /// Only open the specified path; don't walk upward searching.
  /// 1 << 0
  NoSearch = 1,
  /// Search across filesystem boundaries.
  /// 1 << 1
  CrossFS = 2,
  /// Force opening as bare repository, and defer loading its config.
  /// 1 << 2
  Bare = 4,
  /// Don't try appending `/.git` to the specified repository path.
  /// 1 << 3
  NoDotGit = 8,
  /// Respect environment variables like `$GIT_DIR`.
  /// 1 << 4
  FromEnv = 16,
}

// Async tasks below capture only owned, `Send` data (a repository `path`
// String plus the operation's own owned params) on the JS thread. Each
// `compute()` runs on a libuv worker and REOPENS its own worker-local
// `git2::Repository` from `path`, so it never aliases the JS-visible handle the
// main thread still holds (`git2::Repository` is `Send` but NOT `Sync`). The
// reopened handle is dropped before `compute()` returns. Because every field is
// `Send`, these read-only tasks are auto-`Send` and need no `unsafe impl Send`.
//
// A reopened worker handle starts from the on-disk repository state and does
// NOT inherit the in-memory, per-handle overrides the JS-visible `Repository`
// carried (the active `namespace`, which redirects ref/HEAD resolution, and any
// `workdir` override). Each task therefore captures those two on the JS thread
// at call time (`namespace`/`workdir` fields) and re-applies them via
// `restore_worker_handle_state` immediately after reopening — a no-op when
// neither is set, so default repos are unaffected. Both are `Option<String>`
// (Send), so the read tasks stay auto-`Send`.

pub struct GitLastModifiedDateTask {
  path: String,
  open_flags: Option<u32>,
  namespace: Option<String>,
  workdir: Option<String>,
  filepath: String,
  code: GitErrorCode,
}

pub struct GitLatestModifiedDateTask {
  path: String,
  open_flags: Option<u32>,
  namespace: Option<String>,
  workdir: Option<String>,
  filepath: String,
  code: GitErrorCode,
}

pub struct GitCreatedDateTask {
  path: String,
  open_flags: Option<u32>,
  namespace: Option<String>,
  workdir: Option<String>,
  filepath: String,
  code: GitErrorCode,
}

pub struct GitModificationTask {
  path: String,
  open_flags: Option<u32>,
  namespace: Option<String>,
  workdir: Option<String>,
  filepath: String,
  code: GitErrorCode,
}

pub struct GitBulkModificationTask {
  path: String,
  open_flags: Option<u32>,
  namespace: Option<String>,
  workdir: Option<String>,
  filepaths: Vec<String>,
  code: GitErrorCode,
}

pub struct GitStatusTask {
  path: String,
  open_flags: Option<u32>,
  namespace: Option<String>,
  workdir: Option<String>,
  options: Option<StatusOptions>,
  code: GitErrorCode,
}

pub struct GitBlameTask {
  path: String,
  open_flags: Option<u32>,
  namespace: Option<String>,
  workdir: Option<String>,
  filepath: String,
  options: Option<BlameOptions>,
  code: GitErrorCode,
}

pub struct GitCommitTask {
  path: String,
  open_flags: Option<u32>,
  namespace: Option<String>,
  workdir: Option<String>,
  update_ref: Option<String>,
  author: git2::Signature<'static>,
  committer: git2::Signature<'static>,
  message: String,
  tree_oid: git2::Oid,
  parents: Vec<String>,
  code: GitErrorCode,
}

/// Reopen a worker-local `git2::Repository` from `path`, replaying the
/// `RepositoryOpenFlags` the original JS-visible handle was opened with (if
/// any — see `Repository::open_flags`), so a worker sees the same
/// `Bare`/`FromEnv` behavior as the handle the async call was made on. `None`
/// (the common case: `new`/`init`/`discover`/`clone`) is a plain
/// `git2::Repository::open`, identical to prior behavior.
///
/// KNOWN, DELIBERATE limitation (documented + deferred for 1.0): replaying
/// `FromEnv` makes libgit2 re-read env-derived index/odb inputs
/// (`GIT_INDEX_FILE`, `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES`)
/// on the worker at reopen time. git-dir (via `path`), workdir, and namespace
/// (via `restore_worker_handle_state`) are pinned, but those lazily-resolved
/// inputs are not, so mutating them between a sync call and a later `*Async`
/// call on the same handle can diverge. A full pin is out of scope for 1.0:
/// the odb write path needs `libgit2-sys` FFI (git2 0.21 exposes no safe
/// resolved-odb getter/setter), and stripping `FromEnv` would break legitimate
/// constant `GIT_INDEX_FILE`/`GIT_OBJECT_DIRECTORY` overrides.
pub(crate) fn reopen_worker_repo(path: &str, open_flags: Option<u32>) -> Result<git2::Repository> {
  match open_flags {
    Some(flags) => git2::Repository::open_ext(
      path,
      git2::RepositoryOpenFlags::from_bits_truncate(flags),
      Vec::<String>::new(),
    )
    .convert(format!("Failed to open git repo: [{path}]")),
    None => git2::Repository::open(path).convert(format!("Failed to open git repo: [{path}]")),
  }
}

/// Re-apply the in-memory, per-handle repository state that the JS-visible
/// `Repository` carried but a freshly reopened worker handle does not inherit:
/// the active `namespace` (redirects ref/HEAD resolution to
/// `refs/namespaces/<ns>/…`) and any `workdir` override. Both are captured on
/// the JS thread at call time and threaded into the task. `update_gitlink` is
/// `false`: we only restore the in-memory override, never rewrite the gitlink.
/// A no-op when neither is set (the common case), so default repos behave
/// exactly as a freshly reopened handle.
fn restore_worker_handle_state(
  repo: &mut git2::Repository,
  namespace: Option<&str>,
  workdir: Option<&str>,
) -> Result<()> {
  if let Some(ns) = namespace {
    repo
      .set_namespace(ns)
      .convert("Failed to restore repository namespace")?;
  }
  if let Some(wd) = workdir {
    repo
      .set_workdir(Path::new(wd), false)
      .convert("Failed to restore repository workdir")?;
  }
  Ok(())
}

// SAFETY: every field is `Send` EXCEPT the two `git2::Signature<'static>`
// values, which are `!Send` only because the type holds a raw pointer (each is
// an owned `'static` copy produced via `to_owned()` on the main thread, with no
// borrow of any repository). They are *moved* into the task and only ever read
// inside `compute()` on a single worker thread — never shared with, nor
// concurrently accessed by, the main thread. The repository is REOPENED from
// the owned `path` inside `compute()`, so the task never touches the
// JS-visible handle. No aliasing, no concurrent access: the move is sound.
unsafe impl Send for GitCommitTask {}

pub struct GitCloneTask {
  url: String,
  path: String,
  result: Option<git2::Repository>,
  code: GitErrorCode,
}

// `git2::Repository` is `Send` (see git2's `unsafe impl Send for Repository`),
// so `GitCloneTask` — whose fields are all `Send` — is auto-`Send` and needs no
// manual impl. The cloned handle is created inside `compute()` on the worker
// thread, moved out in `resolve()` on the main thread, and (because `compute()`
// completes before `resolve()` runs) is only ever owned by one thread at a time.

impl GitLastModifiedDateTask {
  fn run(&mut self) -> Result<Option<DateTime<Utc>>> {
    let mut repo = reopen_worker_repo(&self.path, self.open_flags)?;
    restore_worker_handle_state(
      &mut repo,
      self.namespace.as_deref(),
      self.workdir.as_deref(),
    )?;
    get_file_modification(&repo, &self.filepath)
      .convert_without_message()
      .map(|value| value.map(|m| m.committer_time))
  }
}

#[napi]
impl Task for GitLastModifiedDateTask {
  type Output = Option<DateTime<Utc>>;
  type JsValue = Option<DateTime<Utc>>;

  fn compute(&mut self) -> napi::Result<Self::Output> {
    self.run().map_err(|mut e| {
      self.code = e.status;
      napi::Error::new(Status::GenericFailure, core::mem::take(&mut e.reason))
    })
  }

  fn resolve(&mut self, _env: napi::Env, output: Self::Output) -> napi::Result<Self::JsValue> {
    Ok(output)
  }

  fn reject(&mut self, env: napi::Env, mut err: Error) -> napi::Result<Self::JsValue> {
    Err(coded_error(
      env,
      self.code,
      core::mem::take(&mut err.reason),
    ))
  }
}

impl GitLatestModifiedDateTask {
  fn run(&mut self) -> Result<i64> {
    let mut repo = reopen_worker_repo(&self.path, self.open_flags)?;
    restore_worker_handle_state(
      &mut repo,
      self.namespace.as_deref(),
      self.workdir.as_deref(),
    )?;
    get_file_modification(&repo, &self.filepath)
      .convert_without_message()?
      .map(|m| m.committer_time.timestamp_millis())
      .ok_or_else(|| {
        napi::Error::new(
          GitErrorCode::GenericError,
          format!("Failed to get commit for [{}]", self.filepath),
        )
      })
  }
}

#[napi]
impl Task for GitLatestModifiedDateTask {
  type Output = i64;
  type JsValue = i64;

  fn compute(&mut self) -> napi::Result<Self::Output> {
    self.run().map_err(|mut e| {
      self.code = e.status;
      napi::Error::new(Status::GenericFailure, core::mem::take(&mut e.reason))
    })
  }

  fn resolve(&mut self, _env: napi::Env, output: Self::Output) -> napi::Result<Self::JsValue> {
    Ok(output)
  }

  fn reject(&mut self, env: napi::Env, mut err: Error) -> napi::Result<Self::JsValue> {
    Err(coded_error(
      env,
      self.code,
      core::mem::take(&mut err.reason),
    ))
  }
}

impl GitCreatedDateTask {
  fn run(&mut self) -> Result<i64> {
    let mut repo = reopen_worker_repo(&self.path, self.open_flags)?;
    restore_worker_handle_state(
      &mut repo,
      self.namespace.as_deref(),
      self.workdir.as_deref(),
    )?;
    get_file_created_date(&repo, &self.filepath)
      .convert_without_message()?
      .map(|d| d.timestamp_millis())
      .ok_or_else(|| {
        napi::Error::new(
          GitErrorCode::GenericError,
          format!("Failed to get created date for [{}]", self.filepath),
        )
      })
  }
}

#[napi]
impl Task for GitCreatedDateTask {
  type Output = i64;
  type JsValue = i64;

  fn compute(&mut self) -> napi::Result<Self::Output> {
    self.run().map_err(|mut e| {
      self.code = e.status;
      napi::Error::new(Status::GenericFailure, core::mem::take(&mut e.reason))
    })
  }

  fn resolve(&mut self, _env: napi::Env, output: Self::Output) -> napi::Result<Self::JsValue> {
    Ok(output)
  }

  fn reject(&mut self, env: napi::Env, mut err: Error) -> napi::Result<Self::JsValue> {
    Err(coded_error(
      env,
      self.code,
      core::mem::take(&mut err.reason),
    ))
  }
}

impl GitModificationTask {
  fn run(&mut self) -> Result<Option<FileModification>> {
    let mut repo = reopen_worker_repo(&self.path, self.open_flags)?;
    restore_worker_handle_state(
      &mut repo,
      self.namespace.as_deref(),
      self.workdir.as_deref(),
    )?;
    // Same enriched wrapper as the sync method (created merged in), so the async
    // result is identical -- computed AFTER reopen + restore.
    get_file_modification_with_created(&repo, &self.filepath).convert_without_message()
  }
}

#[napi]
impl Task for GitModificationTask {
  type Output = Option<FileModification>;
  type JsValue = Option<FileModification>;

  fn compute(&mut self) -> napi::Result<Self::Output> {
    self.run().map_err(|mut e| {
      self.code = e.status;
      napi::Error::new(Status::GenericFailure, core::mem::take(&mut e.reason))
    })
  }

  fn resolve(&mut self, _env: napi::Env, output: Self::Output) -> napi::Result<Self::JsValue> {
    Ok(output)
  }

  fn reject(&mut self, env: napi::Env, mut err: Error) -> napi::Result<Self::JsValue> {
    Err(coded_error(
      env,
      self.code,
      core::mem::take(&mut err.reason),
    ))
  }
}

impl GitBulkModificationTask {
  fn run(&mut self) -> Result<HashMap<String, Option<FileModification>>> {
    let mut repo = reopen_worker_repo(&self.path, self.open_flags)?;
    restore_worker_handle_state(
      &mut repo,
      self.namespace.as_deref(),
      self.workdir.as_deref(),
    )?;
    // Same `_with_created` wrapper as the sync method (GC7) so the async result
    // is byte-identical, including each record's `created` creation commit.
    get_files_modification_with_created(&repo, &self.filepaths).convert_without_message()
  }
}

#[napi]
impl Task for GitBulkModificationTask {
  type Output = HashMap<String, Option<FileModification>>;
  // The map is built off-thread in `compute`; `resolve` wraps it in `FileModMap`
  // so the JS result object is constructed with own-property define semantics
  // (`__proto__`-safe), mirroring the sync `get_files_latest_modified` path.
  type JsValue = FileModMap;

  fn compute(&mut self) -> napi::Result<Self::Output> {
    self.run().map_err(|mut e| {
      self.code = e.status;
      napi::Error::new(Status::GenericFailure, core::mem::take(&mut e.reason))
    })
  }

  fn resolve(&mut self, _env: napi::Env, output: Self::Output) -> napi::Result<Self::JsValue> {
    Ok(FileModMap(output))
  }

  fn reject(&mut self, env: napi::Env, mut err: Error) -> napi::Result<Self::JsValue> {
    Err(coded_error(
      env,
      self.code,
      core::mem::take(&mut err.reason),
    ))
  }
}

impl GitStatusTask {
  fn run(&mut self) -> Result<Vec<FileStatus>> {
    let mut repo = reopen_worker_repo(&self.path, self.open_flags)?;
    restore_worker_handle_state(
      &mut repo,
      self.namespace.as_deref(),
      self.workdir.as_deref(),
    )?;
    collect_statuses(&repo, self.options.clone())
  }
}

#[napi]
impl Task for GitStatusTask {
  type Output = Vec<FileStatus>;
  type JsValue = Vec<FileStatus>;

  fn compute(&mut self) -> napi::Result<Self::Output> {
    self.run().map_err(|mut e| {
      self.code = e.status;
      napi::Error::new(Status::GenericFailure, core::mem::take(&mut e.reason))
    })
  }

  fn resolve(&mut self, _env: napi::Env, output: Self::Output) -> napi::Result<Self::JsValue> {
    Ok(output)
  }

  fn reject(&mut self, env: napi::Env, mut err: Error) -> napi::Result<Self::JsValue> {
    Err(coded_error(
      env,
      self.code,
      core::mem::take(&mut err.reason),
    ))
  }
}

impl GitBlameTask {
  fn run(&mut self) -> Result<Vec<BlameHunk>> {
    let mut repo = reopen_worker_repo(&self.path, self.open_flags)?;
    restore_worker_handle_state(
      &mut repo,
      self.namespace.as_deref(),
      self.workdir.as_deref(),
    )?;
    collect_blame(&repo, &self.filepath, self.options.clone())
  }
}

#[napi]
impl Task for GitBlameTask {
  type Output = Vec<BlameHunk>;
  type JsValue = Vec<BlameHunk>;

  fn compute(&mut self) -> napi::Result<Self::Output> {
    self.run().map_err(|mut e| {
      self.code = e.status;
      napi::Error::new(Status::GenericFailure, core::mem::take(&mut e.reason))
    })
  }

  fn resolve(&mut self, _env: napi::Env, output: Self::Output) -> napi::Result<Self::JsValue> {
    Ok(output)
  }

  fn reject(&mut self, env: napi::Env, mut err: Error) -> napi::Result<Self::JsValue> {
    Err(coded_error(
      env,
      self.code,
      core::mem::take(&mut err.reason),
    ))
  }
}

impl GitCommitTask {
  fn run(&mut self) -> Result<String> {
    let mut repo = reopen_worker_repo(&self.path, self.open_flags)?;
    restore_worker_handle_state(
      &mut repo,
      self.namespace.as_deref(),
      self.workdir.as_deref(),
    )?;
    let tree = repo
      .find_tree(self.tree_oid)
      .convert(format!("Find tree from OID [{}] failed", self.tree_oid))?;
    let parent_commits = self
      .parents
      .iter()
      .map(|oid| {
        let oid = git2::Oid::from_str(oid).convert(format!("Invalid OID [{oid}]"))?;
        repo
          .find_commit(oid)
          .convert(format!("Find commit from OID [{oid}] failed"))
      })
      .collect::<Result<Vec<git2::Commit>>>()?;
    let parent_refs = parent_commits.iter().collect::<Vec<&git2::Commit>>();
    repo
      .commit(
        self.update_ref.as_deref(),
        &self.author,
        &self.committer,
        self.message.as_str(),
        &tree,
        &parent_refs,
      )
      .convert_without_message()
      .map(|oid| oid.to_string())
  }
}

#[napi]
impl Task for GitCommitTask {
  type Output = String;
  type JsValue = String;

  fn compute(&mut self) -> napi::Result<Self::Output> {
    self.run().map_err(|mut e| {
      self.code = e.status;
      napi::Error::new(Status::GenericFailure, core::mem::take(&mut e.reason))
    })
  }

  fn resolve(&mut self, _env: napi::Env, output: Self::Output) -> napi::Result<Self::JsValue> {
    Ok(output)
  }

  fn reject(&mut self, env: napi::Env, mut err: Error) -> napi::Result<Self::JsValue> {
    Err(coded_error(
      env,
      self.code,
      core::mem::take(&mut err.reason),
    ))
  }
}

impl GitCloneTask {
  fn run(&mut self) -> Result<()> {
    let inner = git2::Repository::clone(&self.url, &self.path).convert("Failed to clone repo")?;
    self.result = Some(inner);
    Ok(())
  }
}

#[napi]
impl Task for GitCloneTask {
  type Output = ();
  type JsValue = Repository;

  fn compute(&mut self) -> napi::Result<Self::Output> {
    self.run().map_err(|mut e| {
      self.code = e.status;
      napi::Error::new(Status::GenericFailure, core::mem::take(&mut e.reason))
    })
  }

  fn resolve(&mut self, env: napi::Env, _output: Self::Output) -> napi::Result<Self::JsValue> {
    self
      .result
      .take()
      .map(|inner| Repository {
        inner: Some(inner),
        open_flags: None,
        alive: Arc::new(AtomicBool::new(true)),
      })
      .ok_or_else(|| {
        coded_error(
          env,
          GitErrorCode::GenericError,
          "Clone task produced no repository".to_string(),
        )
      })
  }

  fn reject(&mut self, env: napi::Env, mut err: Error) -> napi::Result<Self::JsValue> {
    Err(coded_error(
      env,
      self.code,
      core::mem::take(&mut err.reason),
    ))
  }
}

#[napi]
pub struct Repository {
  /// The underlying git2 handle. `Some` while the repository is live; set to
  /// `None` by `dispose()`/`free()`, after which every guarded access via
  /// `inner()` throws `"Repository has been disposed"`.
  pub(crate) inner: Option<git2::Repository>,
  /// The raw `RepositoryOpenFlags` bits this repo was opened with via
  /// `openExt`, if any. `None` for every other constructor (`new`, `init`,
  /// `discover`, `clone`, etc.) — meaning a worker reopening this repo's path
  /// with plain `git2::Repository::open` is correct and equivalent. `Some`
  /// only when `Bare`/`FromEnv`-style flags need to be replayed on a
  /// worker-local reopen so async methods (`statusesAsync`/`blameFileAsync`/
  /// etc.) behave like their sync counterparts — see `reopen_worker_repo`.
  pub(crate) open_flags: Option<u32>,
  /// Shared liveness flag. `true` while this repository is live; flipped to
  /// `false` by `dispose()`/`free()`. Every derived handle (Remote, Tree,
  /// Commit, …) holds a `clone` of this same `Arc`, so once the repository is
  /// disposed each guarded derived-handle method observes the flip and throws
  /// `"Repository has been disposed"` instead of dereferencing a freed git2
  /// object (use-after-free). `AtomicBool` (not `Cell`) purely so the handles
  /// can share it via `Arc`; it is only ever touched on the single JS thread —
  /// see `ensure_alive` for the `Relaxed`-ordering rationale.
  pub(crate) alive: Arc<AtomicBool>,
}

impl Repository {
  /// Guarded access to the underlying git2 handle. Returns an error once the
  /// repository has been disposed via `dispose()`/`free()`, routing every
  /// internal access through a single disposed-state check. Reuses the shared
  /// `disposed_error()` so this and every derived-handle guard throw an
  /// IDENTICAL error.
  pub(crate) fn inner(&self) -> Result<&git2::Repository> {
    self.inner.as_ref().ok_or_else(disposed_error)
  }

  /// Mutable counterpart of `inner()`, for the git2 setters that require
  /// `&mut Repository`. Same disposed-state check, identical error.
  fn inner_mut(&mut self) -> Result<&mut git2::Repository> {
    self.inner.as_mut().ok_or_else(disposed_error)
  }
}

#[napi]
impl Repository {
  /// Eagerly release the underlying git2 repository handle
  /// (`git_repository_free`), closing any open packfile file descriptors and
  /// memory-mapped indexes without waiting for JavaScript garbage collection.
  ///
  /// This is idempotent: calling it more than once (or calling `free()`
  /// afterwards) is a no-op.
  ///
  /// After disposal, every throwing method throws
  /// `"Repository has been disposed"`; the `Option`-returning methods
  /// (`workdir()`, `namespace()`, `findRemote()`, `findTree()`,
  /// `findCommit()`, `findTag()`, `findTagByPrefix()`) return `null` instead.
  /// Any handle previously derived from
  /// this repository — `Remote`, `Reference`, `Tree`, `TreeEntry`, `Commit`,
  /// `Tag`, `Branch`, `GitObject`, `Diff`, `RevWalk` and their descendants —
  /// throws the same `"Repository has been disposed"` error on use, whether it
  /// is the receiver or an argument passed to another method. This is
  /// machine-enforced (mirroring better-sqlite3's `db.close()`), not merely a
  /// documented contract.
  ///
  /// Disposal does NOT cancel `*Async` operations already in flight: a worker
  /// scheduled before `dispose()` reopens the repository from its path on its
  /// own thread and runs to completion (its promise still resolves and refs or
  /// objects may change on disk), because it never touches this freed handle.
  /// New `*Async` calls made after disposal throw synchronously. To cancel a
  /// pending async operation, pass an `AbortSignal` to the `*Async` method
  /// rather than relying on `dispose()`.
  ///
  /// `Symbol.dispose` cannot be generated by napi, so `using` support is
  /// opt-in via a single line at startup:
  ///
  /// ```js
  /// Repository.prototype[Symbol.dispose] ??= Repository.prototype.dispose
  /// ```
  #[napi]
  pub fn dispose(&mut self) {
    self.inner = None;
    // Flip the shared flag so every derived handle's `ensure_alive` guard now
    // throws instead of dereferencing the freed git2 object. `Relaxed` is
    // sufficient — repo and handles share the single JS thread (see
    // `ensure_alive`). Idempotent: a second `dispose()`/`free()` just re-stores
    // `false`.
    self.alive.store(false, Ordering::Relaxed);
  }

  /// Alias for `dispose()`. Eagerly releases the underlying git2 repository
  /// handle; idempotent. See `dispose()` for the full disposal contract.
  #[napi]
  pub fn free(&mut self) {
    self.dispose();
  }

  #[napi(factory)]
  pub fn init(p: String) -> Result<Repository> {
    INIT_GIT_CONFIG
      .as_ref()
      .map_err(|err| Error::new(err.status, err.reason.clone()))?;
    Ok(Self {
      inner: Some(git2::Repository::init(&p).convert("Failed to init git repo")?),
      open_flags: None,
      alive: Arc::new(AtomicBool::new(true)),
    })
  }

  #[napi(factory)]
  /// Find and open an existing repository, with additional options.
  ///
  /// `flags` is a raw bitset of `RepositoryOpenFlags` OR-ed together (e.g.
  /// `RepositoryOpenFlags.NoSearch | RepositoryOpenFlags.CrossFS`). Unknown
  /// bits are ignored.
  ///
  /// - `RepositoryOpenFlags.NoSearch`: only open the repository at `path`; do
  ///   not walk upward through parent directories searching for one.
  /// - `RepositoryOpenFlags.CrossFS`: when searching upward, allow crossing
  ///   filesystem boundaries.
  /// - `RepositoryOpenFlags.Bare`: force opening as a bare repository (ignore
  ///   any working directory) and defer loading its config.
  /// - `RepositoryOpenFlags.NoDotGit`: don't try appending `/.git` to `path`.
  /// - `RepositoryOpenFlags.FromEnv`: resolve the repository from the same
  ///   environment variables git honors (ignores the other flags and
  ///   `ceilingDirs`).
  ///
  ///   Note: a `FromEnv` handle re-consults the environment when an `*Async`
  ///   method reopens it on a worker thread. The git directory, working
  ///   directory, and namespace are re-pinned to this handle's resolved
  ///   values, but environment-derived index/object inputs (notably
  ///   `GIT_INDEX_FILE`, `GIT_OBJECT_DIRECTORY`, and
  ///   `GIT_ALTERNATE_OBJECT_DIRECTORIES`) are re-read from the *current*
  ///   process environment at reopen time. Mutating those variables between a
  ///   synchronous call and a later `*Async` call on the same handle can make
  ///   the two observe different index/object state. For stable results, do
  ///   not change those variables mid-flight, or open without `FromEnv`.
  ///
  /// `ceilingDirs` is a list of absolute paths at which the upward search stops
  /// (ignored when `RepositoryOpenFlags.FromEnv` is set).
  pub fn open_ext(path: String, flags: u32, ceiling_dirs: Vec<String>) -> Result<Repository> {
    INIT_GIT_CONFIG
      .as_ref()
      .map_err(|err| Error::new(err.status, err.reason.clone()))?;
    Ok(Self {
      inner: Some(
        git2::Repository::open_ext(
          path,
          git2::RepositoryOpenFlags::from_bits_truncate(flags),
          ceiling_dirs,
        )
        .convert("Failed to open git repo")?,
      ),
      open_flags: Some(flags),
      alive: Arc::new(AtomicBool::new(true)),
    })
  }

  #[napi(factory)]
  /// Attempt to open an already-existing repository at or above `path`
  ///
  /// This starts at `path` and looks up the filesystem hierarchy
  /// until it finds a repository.
  pub fn discover(path: String) -> Result<Repository> {
    INIT_GIT_CONFIG
      .as_ref()
      .map_err(|err| Error::new(err.status, err.reason.clone()))?;
    Ok(Self {
      inner: Some(
        git2::Repository::discover(&path)
          .convert(format!("Discover git repo from [{path}] failed"))?,
      ),
      open_flags: None,
      alive: Arc::new(AtomicBool::new(true)),
    })
  }

  #[napi(factory)]
  /// Creates a new `--bare` repository in the specified folder.
  ///
  /// The folder must exist prior to invoking this function.
  pub fn init_bare(path: String) -> Result<Self> {
    Ok(Self {
      inner: Some(git2::Repository::init_bare(path).convert("Failed to init bare repo")?),
      open_flags: None,
      alive: Arc::new(AtomicBool::new(true)),
    })
  }

  #[napi(factory)]
  /// Clone a remote repository.
  ///
  /// See the `RepoBuilder` struct for more information. This function will
  /// delegate to a fresh `RepoBuilder`
  pub fn clone(url: String, path: String) -> Result<Self> {
    Ok(Self {
      inner: Some(git2::Repository::clone(&url, path).convert("Failed to clone repo")?),
      open_flags: None,
      alive: Arc::new(AtomicBool::new(true)),
    })
  }

  #[napi]
  /// Asynchronous variant of `clone`, performed off the main thread.
  ///
  /// The network/clone work runs on a worker thread and the resulting
  /// `Repository` is constructed on the main thread once the clone completes.
  ///
  /// Safety: the resulting `Repository` only exists once the promise resolves; the
  /// underlying git2 handle is not `Sync`, so use it only from the main thread.
  pub fn clone_async(
    url: String,
    path: String,
    signal: Option<AbortSignal>,
  ) -> AsyncTask<GitCloneTask> {
    AsyncTask::with_optional_signal(
      GitCloneTask {
        url,
        path,
        result: None,
        code: GitErrorCode::GenericError,
      },
      signal,
    )
  }

  #[napi(factory)]
  /// Clone a remote repository, initialize and update its submodules
  /// recursively.
  ///
  /// This is similar to `git clone --recursive`.
  pub fn clone_recurse(url: String, path: String) -> Result<Self> {
    Ok(Self {
      inner: Some(
        git2::Repository::clone_recurse(&url, path).convert("Failed to clone repo recursively")?,
      ),
      open_flags: None,
      alive: Arc::new(AtomicBool::new(true)),
    })
  }

  #[napi(constructor)]
  /// Attempt to open an already-existing repository at `path`.
  ///
  /// The path can point to either a normal or bare repository.
  pub fn new(git_dir: String) -> Result<Self> {
    INIT_GIT_CONFIG
      .as_ref()
      .map_err(|err| Error::new(err.status, err.reason.clone()))?;
    Ok(Self {
      inner: Some(git2::Repository::open(&git_dir).convert("Failed to open git repo")?),
      open_flags: None,
      alive: Arc::new(AtomicBool::new(true)),
    })
  }

  #[napi]
  /// Retrieve and resolve the reference pointed at by HEAD.
  pub fn head(
    &self,
    self_ref: Reference<Repository>,
    env: Env,
  ) -> napi::Result<reference::Reference> {
    Ok(reference::Reference {
      inner: self_ref.share_with(env, |repo| {
        repo
          .inner()
          .code_into(env)?
          .head()
          .convert("Get the HEAD of Repository failed")
          .code_into(env)
      })?,
      alive: self.alive.clone(),
    })
  }

  #[napi]
  /// Get the configuration file for this repository.
  ///
  /// If a configuration file has not been set, the default config set for the
  /// repository will be returned, including global and system configurations.
  pub fn config(&self) -> Result<Config> {
    Ok(Config {
      inner: self.inner()?.config().convert_without_message()?,
      alive: self.alive.clone(),
    })
  }

  #[napi]
  /// Create a new action signature with default user and now timestamp.
  ///
  /// This looks up the `user.name` and `user.email` from the configuration and
  /// uses the current time as the timestamp. It returns an error if either the
  /// `user.name` or `user.email` are not set.
  pub fn signature(&self) -> Result<Signature> {
    Ok(Signature::from_git2(
      self.inner()?.signature().convert_without_message()?,
    ))
  }

  #[napi]
  /// Tests whether this repository is a shallow clone.
  pub fn is_shallow(&self) -> Result<bool> {
    Ok(self.inner()?.is_shallow())
  }

  #[napi]
  /// Tests whether this repository is empty.
  pub fn is_empty(&self) -> Result<bool> {
    self.inner()?.is_empty().convert_without_message()
  }

  #[napi]
  /// Tests whether this repository is a worktree.
  pub fn is_worktree(&self) -> Result<bool> {
    Ok(self.inner()?.is_worktree())
  }

  #[napi]
  /// Returns the path to the `.git` folder for normal repositories or the
  /// repository itself for bare repositories.
  pub fn path<'env>(&'env self, env: &'env Env) -> napi::Result<JsString<'env>> {
    path_to_javascript_string(env, self.inner().code_into(*env)?.path())
  }

  #[napi]
  /// Returns the current state of this repository
  pub fn state(&self) -> Result<RepositoryState> {
    Ok(self.inner()?.state().into())
  }

  #[napi]
  /// Get the path of the working directory for this repository.
  ///
  /// If this repository is bare, then `None` is returned.
  pub fn workdir<'env>(&'env self, env: &'env Env) -> Option<JsString<'env>> {
    self
      .inner()
      .ok()?
      .workdir()
      .and_then(move |path| path_to_javascript_string(env, path).ok())
  }

  #[napi]
  /// Set the path to the working directory for this repository.
  ///
  /// If `update_link` is true, create/update the gitlink file in the workdir
  /// and set config "core.worktree" (if workdir is not the parent of the .git
  /// directory).
  pub fn set_workdir(&mut self, path: String, update_gitlink: bool) -> Result<()> {
    self
      .inner_mut()?
      .set_workdir(PathBuf::from(path).as_path(), update_gitlink)
      .convert_without_message()?;
    Ok(())
  }

  #[napi]
  /// Get the currently active namespace for this repository.
  ///
  /// If there is no namespace, or the namespace is not a valid utf8 string,
  /// `None` is returned.
  pub fn namespace(&self) -> Option<String> {
    self
      .inner()
      .ok()?
      .namespace()
      .ok()
      .flatten()
      .map(|n| n.to_owned())
  }

  #[napi]
  /// Set the active namespace for this repository.
  pub fn set_namespace(&mut self, namespace: String) -> Result<()> {
    self
      .inner_mut()?
      .set_namespace(&namespace)
      .convert_without_message()?;
    Ok(())
  }

  #[napi]
  /// Remove the active namespace for this repository.
  pub fn remove_namespace(&mut self) -> Result<()> {
    self
      .inner_mut()?
      .remove_namespace()
      .convert_without_message()?;
    Ok(())
  }

  #[napi]
  /// Retrieves the Git merge message (the contents of `.git/MERGE_MSG`).
  /// Remember to remove the message when finished.
  pub fn merge_message(&self) -> Result<String> {
    self
      .inner()?
      .message()
      .convert("Failed to get Git merge message")
  }

  #[napi]
  /// Remove the Git merge message (`.git/MERGE_MSG`).
  pub fn remove_merge_message(&self) -> Result<()> {
    self
      .inner()?
      .remove_message()
      .convert("Remove the Git merge message failed")
  }

  #[napi]
  /// List all remotes for a given repository
  pub fn remotes(&self) -> Result<Vec<String>> {
    self
      .inner()?
      .remotes()
      .map(|remotes| {
        remotes
          .into_iter()
          .filter_map(|name| name.ok().map(|name| name.to_owned()))
          .collect()
      })
      .convert("Fetch remotes failed")
  }

  #[napi]
  /// Get the information for a particular remote
  pub fn find_remote(
    &self,
    self_ref: Reference<Repository>,
    env: Env,
    name: String,
  ) -> Option<Remote> {
    let repo_path = self.inner().ok()?.path().to_string_lossy().into_owned();
    let open_flags = self.open_flags;
    Some(Remote {
      inner: self_ref
        .share_with(env, move |repo| {
          repo
            .inner()
            .code_into(env)?
            .find_remote(&name)
            .convert(format!("Failed to get remote [{}]", name))
            .code_into(env)
        })
        .ok()?,
      repo_path,
      open_flags,
      alive: self.alive.clone(),
    })
  }

  #[napi]
  /// Add a remote with the default fetch refspec to the repository's
  /// configuration.
  pub fn remote(
    &mut self,
    env: Env,
    this: Reference<Repository>,
    name: String,
    url: String,
  ) -> napi::Result<Remote> {
    let repo_path = self
      .inner()
      .code_into(env)?
      .path()
      .to_string_lossy()
      .into_owned();
    let open_flags = self.open_flags;
    Ok(Remote {
      inner: this.share_with(env, move |repo| {
        repo
          .inner()
          .code_into(env)?
          .remote(&name, &url)
          .convert(format!("Failed to add remote [{}]", name))
          .code_into(env)
      })?,
      repo_path,
      open_flags,
      alive: self.alive.clone(),
    })
  }

  #[napi]
  /// Add a remote with the provided fetch refspec to the repository's
  /// configuration.
  pub fn remote_with_fetch(
    &mut self,
    env: Env,
    this: Reference<Repository>,
    name: String,
    url: String,
    refspec: String,
  ) -> napi::Result<Remote> {
    let repo_path = self
      .inner()
      .code_into(env)?
      .path()
      .to_string_lossy()
      .into_owned();
    let open_flags = self.open_flags;
    Ok(Remote {
      inner: this.share_with(env, move |repo| {
        repo
          .inner()
          .code_into(env)?
          .remote_with_fetch(&name, &url, &refspec)
          .convert("Failed to add remote")
          .code_into(env)
      })?,
      repo_path,
      open_flags,
      alive: self.alive.clone(),
    })
  }

  #[napi]
  /// Create an anonymous remote
  ///
  /// Create a remote with the given URL and refspec in memory. You can use
  /// this when you have a URL instead of a remote's name. Note that anonymous
  /// remotes cannot be converted to persisted remotes.
  pub fn remote_anonymous(
    &self,
    env: Env,
    this: Reference<Repository>,
    url: String,
  ) -> napi::Result<Remote> {
    let repo_path = self
      .inner()
      .code_into(env)?
      .path()
      .to_string_lossy()
      .into_owned();
    let open_flags = self.open_flags;
    Ok(Remote {
      inner: this.share_with(env, move |repo| {
        repo
          .inner()
          .code_into(env)?
          .remote_anonymous(&url)
          .convert("Failed to create anonymous remote")
          .code_into(env)
      })?,
      repo_path,
      open_flags,
      alive: self.alive.clone(),
    })
  }

  #[napi]
  /// Give a remote a new name
  ///
  /// All remote-tracking branches and configuration settings for the remote
  /// are updated.
  ///
  /// A temporary in-memory remote cannot be given a name with this method.
  ///
  /// No loaded instances of the remote with the old name will change their
  /// name or their list of refspecs.
  ///
  /// The returned array of strings is a list of the non-default refspecs
  /// which cannot be renamed and are returned for further processing by the
  /// caller.
  pub fn remote_rename(&self, name: String, new_name: String) -> Result<Vec<String>> {
    Ok(
      self
        .inner()?
        .remote_rename(&name, &new_name)
        .convert(format!("Failed to rename remote [{}]", name))?
        .into_iter()
        .filter_map(|s| s.ok().map(|s| s.to_owned()))
        .collect::<Vec<_>>(),
    )
  }

  #[napi]
  /// Delete an existing persisted remote.
  ///
  /// All remote-tracking branches and configuration settings for the remote
  /// will be removed.
  pub fn remote_delete(&self, env: Env, name: String) -> napi::Result<&Self> {
    self
      .inner()
      .code_into(env)?
      .remote_delete(&name)
      .convert_without_message()
      .code_into(env)?;
    Ok(self)
  }

  #[napi]
  /// Add a fetch refspec to the remote's configuration
  ///
  /// Add the given refspec to the fetch list in the configuration for the
  /// named remote, without loading it. No loaded remote instances will be
  /// affected.
  pub fn remote_add_fetch(&self, env: Env, name: String, refspec: String) -> napi::Result<&Self> {
    self
      .inner()
      .code_into(env)?
      .remote_add_fetch(&name, &refspec)
      .convert_without_message()
      .code_into(env)?;
    Ok(self)
  }

  #[napi]
  /// Add a push refspec to the remote's configuration.
  ///
  /// Add the given refspec to the push list in the configuration. No
  /// loaded remote instances will be affected.
  pub fn remote_add_push(&self, env: Env, name: String, refspec: String) -> napi::Result<&Self> {
    self
      .inner()
      .code_into(env)?
      .remote_add_push(&name, &refspec)
      .convert_without_message()
      .code_into(env)?;
    Ok(self)
  }

  #[napi]
  /// Set the URL of a remote in the repository's configuration.
  ///
  /// Updates the configured fetch URL for the named remote. No loaded
  /// remote instances will be affected.
  pub fn remote_set_url(&self, env: Env, name: String, url: String) -> napi::Result<&Self> {
    self
      .inner()
      .code_into(env)?
      .remote_set_url(&name, &url)
      .convert_without_message()
      .code_into(env)?;
    Ok(self)
  }

  #[napi]
  /// Set the remote's URL for pushing in the configuration.
  ///
  /// Remote objects already in memory will not be affected. This assumes
  /// the common case of a single-url remote and will otherwise return an
  /// error.
  ///
  /// `None` indicates that it should be cleared.
  pub fn remote_set_push_url(
    &self,
    env: Env,
    name: String,
    url: Option<String>,
  ) -> napi::Result<&Self> {
    self
      .inner()
      .code_into(env)?
      .remote_set_pushurl(&name, url.as_deref())
      .convert_without_message()
      .code_into(env)?;
    Ok(self)
  }

  #[napi]
  /// Lookup a reference to one of the objects in a repository.
  pub fn find_tree(&self, oid: String, self_ref: Reference<Repository>, env: Env) -> Option<Tree> {
    Some(Tree {
      inner: TreeParent::Repository(
        self_ref
          .share_with(env, |repo| {
            repo
              .inner()
              .code_into(env)?
              .find_tree(
                git2::Oid::from_str(oid.as_str())
                  .convert(format!("Invalid OID [{oid}]"))
                  .code_into(env)?,
              )
              .convert(format!("Find tree from OID [{oid}] failed"))
              .code_into(env)
          })
          .ok()?,
      ),
      alive: self.alive.clone(),
    })
  }

  #[napi]
  pub fn find_commit(
    &self,
    oid: String,
    this_ref: Reference<Repository>,
    env: Env,
  ) -> Option<Commit> {
    let commit = this_ref
      .share_with(env, |repo| {
        repo
          .inner()
          .code_into(env)?
          .find_commit_by_prefix(&oid)
          .convert(format!("Find commit from OID [{oid}] failed"))
          .code_into(env)
      })
      .ok()?;
    Some(Commit {
      inner: CommitInner::Repository(commit),
      alive: self.alive.clone(),
    })
  }

  #[napi]
  /// List the branches in the repository.
  ///
  /// Pass `filter` to restrict the listing to local or remote branches; omit it
  /// to list both. Branches whose names are not valid utf-8 are skipped (they
  /// cannot be re-resolved by name).
  pub fn branches(
    &self,
    this_ref: Reference<Repository>,
    env: Env,
    filter: Option<BranchType>,
  ) -> napi::Result<Vec<Branch>> {
    // The `Branches<'repo>` iterator yields branches borrowing the repository,
    // which cannot escape into a `SharedReference`. Collect each branch's name
    // and type first, then rebuild owned `Branch`es by re-finding them.
    let mut specs: Vec<(String, git2::BranchType)> = Vec::new();
    {
      let branches = self
        .inner()
        .code_into(env)?
        .branches(filter.map(Into::into))
        .convert("Failed to list branches")
        .code_into(env)?;
      for branch in branches {
        let (branch, branch_type) = branch.convert_without_message().code_into(env)?;
        // Read the raw bytes: `git2::Branch::name()` errors on a non-UTF-8 name,
        // which would fail the whole listing instead of skipping that branch.
        let name = branch
          .name_bytes()
          .convert_without_message()
          .code_into(env)?;
        if let Ok(name) = std::str::from_utf8(name) {
          specs.push((name.to_owned(), branch_type));
        }
      }
    }
    let mut result = Vec::with_capacity(specs.len());
    for (name, branch_type) in specs {
      let inner = this_ref.clone(env)?.share_with(env, move |repo| {
        repo
          .inner()
          .code_into(env)?
          .find_branch(&name, branch_type)
          .convert(format!("Find branch [{name}] failed"))
          .code_into(env)
      })?;
      result.push(Branch {
        inner,
        alive: self.alive.clone(),
      });
    }
    Ok(result)
  }

  #[napi]
  /// Lookup a branch by its name in a repository.
  ///
  /// Returns `null` when no branch with that name and type exists.
  pub fn find_branch(
    &self,
    this_ref: Reference<Repository>,
    env: Env,
    name: String,
    branch_type: BranchType,
  ) -> napi::Result<Option<Branch>> {
    let branch_type: git2::BranchType = branch_type.into();
    // Probe first so a genuine "not found" maps to `None` while other errors
    // surface, and the `SharedReference` is only built when the branch exists.
    if let Err(err) = self.inner().code_into(env)?.find_branch(&name, branch_type) {
      if err.code() == git2::ErrorCode::NotFound {
        return Ok(None);
      }
      return Err(err)
        .convert(format!("Find branch [{name}] failed"))
        .code_into(env);
    }
    let inner = this_ref.share_with(env, move |repo| {
      repo
        .inner()
        .code_into(env)?
        .find_branch(&name, branch_type)
        .convert(format!("Find branch [{name}] failed"))
        .code_into(env)
    })?;
    Ok(Some(Branch {
      inner,
      alive: self.alive.clone(),
    }))
  }

  #[napi]
  /// Create a new branch pointing at a target commit.
  ///
  /// A new direct reference will be created pointing to this target commit. If
  /// `force` is true and a branch already exists with the given name, it will
  /// be replaced.
  pub fn branch(
    &self,
    this_ref: Reference<Repository>,
    env: Env,
    branch_name: String,
    target: &Commit,
    force: bool,
  ) -> napi::Result<Branch> {
    // Guard the argument handle: passing a `Commit` from a disposed repository
    // would otherwise deref freed git2 state (arg-side use-after-free).
    ensure_alive(&target.alive).code_into(env)?;
    // Create the branch ref; the returned borrowed branch is dropped, then the
    // owned `Branch` is rebuilt by re-finding it inside `share_with`.
    self
      .inner()
      .code_into(env)?
      .branch(&branch_name, &target.inner, force)
      .convert(format!("Failed to create branch [{branch_name}]"))
      .code_into(env)?;
    let inner = this_ref.share_with(env, move |repo| {
      repo
        .inner()
        .code_into(env)?
        .find_branch(&branch_name, git2::BranchType::Local)
        .convert(format!("Find branch [{branch_name}] failed"))
        .code_into(env)
    })?;
    Ok(Branch {
      inner,
      alive: self.alive.clone(),
    })
  }

  #[napi]
  /// Check out the tree pointed to by `treeish` (a commit, tag or tree object),
  /// updating the working directory to match.
  ///
  /// This does NOT update HEAD; pair it with `set_head` to switch branches.
  /// The checkout is **safe** by default — pass `options.force = true` to
  /// overwrite local modifications.
  pub fn checkout_tree(&self, treeish: &GitObject, options: Option<CheckoutOptions>) -> Result<()> {
    ensure_alive(&treeish.alive)?;
    let mut builder = build_checkout_builder(options)?;
    self
      .inner()?
      .checkout_tree(&treeish.inner, Some(&mut builder))
      .convert_without_message()
  }

  #[napi]
  /// Update files in the index and the working tree to match the content of
  /// the tree pointed at by HEAD.
  ///
  /// The checkout is **safe** by default — pass `options.force = true` to
  /// overwrite local modifications.
  pub fn checkout_head(&self, options: Option<CheckoutOptions>) -> Result<()> {
    let mut builder = build_checkout_builder(options)?;
    self
      .inner()?
      .checkout_head(Some(&mut builder))
      .convert_without_message()
  }

  #[napi]
  /// Update files in the working tree to match the content of the repository's
  /// index.
  ///
  /// The checkout is **safe** by default — pass `options.force = true` to
  /// overwrite local modifications.
  pub fn checkout_index(&self, options: Option<CheckoutOptions>) -> Result<()> {
    let mut builder = build_checkout_builder(options)?;
    self
      .inner()?
      .checkout_index(None, Some(&mut builder))
      .convert_without_message()
  }

  #[napi]
  /// Make HEAD point to the reference named `refname`.
  ///
  /// If `refname` names an existing branch, HEAD becomes a symbolic reference
  /// to that branch; otherwise it points to a not-yet-existing branch. This
  /// does not touch the working directory — checkout separately.
  pub fn set_head(&self, refname: String) -> Result<()> {
    self.inner()?.set_head(&refname).convert_without_message()
  }

  #[napi]
  /// Make HEAD point directly at the commit with the given OID, detaching it
  /// from any branch.
  pub fn set_head_detached(&self, oid: String) -> Result<()> {
    let oid = git2::Oid::from_str(&oid).convert(format!("Invalid OID [{oid}]"))?;
    self
      .inner()?
      .set_head_detached(oid)
      .convert_without_message()
  }

  #[napi]
  /// Create a new direct reference named `name` pointing at the object `oid`.
  ///
  /// If `force` is true and a reference already exists with the given name, it
  /// will be overwritten; otherwise the call fails. `log_message` is recorded
  /// in the reflog.
  pub fn reference(
    &self,
    this_ref: Reference<Repository>,
    env: Env,
    name: String,
    oid: String,
    force: bool,
    log_message: String,
  ) -> napi::Result<reference::Reference> {
    Ok(reference::Reference {
      inner: this_ref.share_with(env, move |repo| {
        let oid = git2::Oid::from_str(&oid)
          .convert(format!("Invalid OID [{oid}]"))
          .code_into(env)?;
        repo
          .inner()
          .code_into(env)?
          .reference(&name, oid, force, &log_message)
          .convert(format!("Failed to create reference [{name}]"))
          .code_into(env)
      })?,
      alive: self.alive.clone(),
    })
  }

  #[napi]
  /// Create a new symbolic reference named `name` pointing at the reference
  /// named `target` (e.g. `refs/heads/main`).
  ///
  /// If `force` is true and a reference already exists with the given name, it
  /// will be overwritten; otherwise the call fails. `log_message` is recorded
  /// in the reflog.
  pub fn reference_symbolic(
    &self,
    this_ref: Reference<Repository>,
    env: Env,
    name: String,
    target: String,
    force: bool,
    log_message: String,
  ) -> napi::Result<reference::Reference> {
    Ok(reference::Reference {
      inner: this_ref.share_with(env, move |repo| {
        repo
          .inner()
          .code_into(env)?
          .reference_symbolic(&name, &target, force, &log_message)
          .convert(format!("Failed to create symbolic reference [{name}]"))
          .code_into(env)
      })?,
      alive: self.alive.clone(),
    })
  }

  #[napi]
  /// Create a new tag in the repository from an object
  ///
  /// A new reference will also be created pointing to this tag object. If
  /// `force` is true and a reference already exists with the given name,
  /// it'll be replaced.
  ///
  /// The message will not be cleaned up.
  ///
  /// The tag name will be checked for validity. You must avoid the characters
  /// '~', '^', ':', ' \ ', '?', '[', and '*', and the sequences ".." and " @
  /// {" which have special meaning to revparse.
  pub fn tag(
    &self,
    name: String,
    target: &GitObject,
    tagger: &Signature,
    message: String,
    force: bool,
  ) -> Result<String> {
    ensure_alive(&target.alive)?;
    ensure_alive(&tagger.alive)?;
    self
      .inner()?
      .tag(&name, &target.inner, &tagger.inner, &message, force)
      .map(|o| o.to_string())
      .convert("Failed to create tag")
  }

  #[napi]
  /// Create a new tag in the repository from an object without creating a reference.
  ///
  /// The message will not be cleaned up.
  ///
  /// The tag name will be checked for validity. You must avoid the characters
  /// '~', '^', ':', ' \ ', '?', '[', and '*', and the sequences ".." and " @
  /// {" which have special meaning to revparse.
  pub fn tag_annotation(
    &self,
    name: String,
    target: &GitObject,
    tagger: &Signature,
    message: String,
  ) -> Result<String> {
    ensure_alive(&target.alive)?;
    ensure_alive(&tagger.alive)?;
    self
      .inner()?
      .tag_annotation_create(&name, &target.inner, &tagger.inner, &message)
      .map(|o| o.to_string())
      .convert("Failed to create tag annotation")
  }

  #[napi]
  /// Create a new lightweight tag pointing at a target object
  ///
  /// A new direct reference will be created pointing to this target object.
  /// If force is true and a reference already exists with the given name,
  /// it'll be replaced.
  pub fn tag_lightweight(&self, name: String, target: &GitObject, force: bool) -> Result<String> {
    ensure_alive(&target.alive)?;
    self
      .inner()?
      .tag_lightweight(&name, &target.inner, force)
      .map(|o| o.to_string())
      .convert("Failed to create lightweight tag")
  }

  #[napi]
  /// Lookup a tag object from the repository.
  ///
  /// Returns `null` when no tag object with that OID exists.
  pub fn find_tag(
    &self,
    env: Env,
    this: Reference<Repository>,
    oid: String,
  ) -> napi::Result<Option<Tag>> {
    let oid = git2::Oid::from_str(oid.as_str())
      .convert(format!("Invalid OID [{oid}]"))
      .code_into(env)?;
    // A disposed repository has no tags to resolve, so return `None`
    // (consistent with findRemote/findTree/findCommit) rather than throwing.
    let Some(repo) = self.inner.as_ref() else {
      return Ok(None);
    };
    // Probe first so a genuine "not found" maps to `None` while other errors
    // surface, and the `SharedReference` is only built when the tag exists.
    if let Err(err) = repo.find_tag(oid) {
      if err.code() == git2::ErrorCode::NotFound {
        return Ok(None);
      }
      return Err(err)
        .convert(format!("Find tag from OID [{oid}] failed"))
        .code_into(env);
    }
    let inner = this.share_with(env, move |repo| {
      repo
        .inner()
        .code_into(env)?
        .find_tag(oid)
        .convert(format!("Find tag from OID [{oid}] failed"))
        .code_into(env)
    })?;
    Ok(Some(Tag {
      inner,
      alive: self.alive.clone(),
    }))
  }

  #[napi]
  /// Lookup a tag object by prefix hash from the repository.
  ///
  /// Returns `null` when no tag object matches the prefix.
  pub fn find_tag_by_prefix(
    &self,
    env: Env,
    this: Reference<Repository>,
    prefix_hash: String,
  ) -> napi::Result<Option<Tag>> {
    // A disposed repository has no tags to resolve, so return `None`
    // (consistent with findRemote/findTree/findCommit) rather than throwing.
    let Some(repo) = self.inner.as_ref() else {
      return Ok(None);
    };
    // Probe first so a genuine "not found" maps to `None` while other errors
    // surface, and the `SharedReference` is only built when the tag exists.
    if let Err(err) = repo.find_tag_by_prefix(&prefix_hash) {
      if err.code() == git2::ErrorCode::NotFound {
        return Ok(None);
      }
      return Err(err)
        .convert(format!("Find tag from OID [{prefix_hash}] failed"))
        .code_into(env);
    }
    let inner = this.share_with(env, move |repo| {
      repo
        .inner()
        .code_into(env)?
        .find_tag_by_prefix(&prefix_hash)
        .convert(format!("Find tag from OID [{prefix_hash}] failed"))
        .code_into(env)
    })?;
    Ok(Some(Tag {
      inner,
      alive: self.alive.clone(),
    }))
  }

  #[napi]
  /// Delete an existing tag reference.
  ///
  /// The tag name will be checked for validity, see `tag` for some rules
  /// about valid names.
  pub fn tag_delete(&self, name: String) -> Result<()> {
    self.inner()?.tag_delete(&name).convert_without_message()?;
    Ok(())
  }

  #[napi]
  /// Get a list with all the tags in the repository.
  ///
  /// An optional fnmatch pattern can also be specified.
  pub fn tag_names(&self, pattern: Option<String>) -> Result<Vec<String>> {
    self
      .inner()?
      .tag_names(pattern.as_deref())
      .convert("Failed to get tag names")
      .map(|tags| {
        tags
          .into_iter()
          .filter_map(|s| s.ok().map(|s| s.to_owned()))
          .collect()
      })
  }

  #[napi]
  /// iterate over all tags calling `cb` on each.
  ///
  /// The callback receives a single `TagForeachItem` object carrying the tag's
  /// OID (`id`, a 40-char hex string) and its raw reference name (`nameBytes`,
  /// a `Buffer`). Return `true` to continue iteration, `false` to stop.
  pub fn tag_foreach(&self, cb: Function<TagForeachItem, bool>) -> Result<()> {
    self
      .inner()?
      .tag_foreach(|oid, name| {
        cb.call(TagForeachItem {
          id: oid.to_string(),
          name_bytes: name.to_vec().into(),
        })
        .unwrap_or(false)
      })
      .convert_without_message()
  }

  #[napi]
  /// Create a diff between a tree and the working directory.
  ///
  /// The tree you provide will be used for the "old_file" side of the delta,
  /// and the working directory will be used for the "new_file" side.
  ///
  /// This is not the same as `git diff <treeish>` or `git diff-index
  /// <treeish>`.  Those commands use information from the index, whereas this
  /// function strictly returns the differences between the tree and the files
  /// in the working directory, regardless of the state of the index.  Use
  /// `tree_to_workdir_with_index` to emulate those commands.
  ///
  /// To see difference between this and `tree_to_workdir_with_index`,
  /// consider the example of a staged file deletion where the file has then
  /// been put back into the working dir and further modified.  The
  /// tree-to-workdir diff for that file is 'modified', but `git diff` would
  /// show status 'deleted' since there is a staged delete.
  ///
  /// If `None` is passed for `tree`, then an empty tree is used.
  pub fn diff_tree_to_workdir(
    &self,
    env: Env,
    self_reference: Reference<Repository>,
    old_tree: Option<&Tree>,
    options: Option<DiffOptions>,
  ) -> napi::Result<Diff> {
    if let Some(t) = old_tree {
      ensure_alive(&t.alive).code_into(env)?;
    }
    let mut diff_options = build_diff_options(options);
    Ok(Diff {
      inner: self_reference.share_with(env, |repo| {
        repo
          .inner()
          .code_into(env)?
          .diff_tree_to_workdir(old_tree.map(|t| t.inner()), Some(&mut diff_options))
          .convert_without_message()
          .code_into(env)
      })?,
      alive: self.alive.clone(),
    })
  }

  #[napi]
  /// Create a diff between a tree and the working directory using index data
  /// to account for staged deletes, tracked files, etc.
  ///
  /// This emulates `git diff <tree>` by diffing the tree to the index and
  /// the index to the working directory and blending the results into a
  /// single diff that includes staged deleted, etc.
  pub fn diff_tree_to_workdir_with_index(
    &self,
    env: Env,
    self_reference: Reference<Repository>,
    old_tree: Option<&Tree>,
    options: Option<DiffOptions>,
  ) -> napi::Result<Diff> {
    if let Some(t) = old_tree {
      ensure_alive(&t.alive).code_into(env)?;
    }
    let mut diff_options = build_diff_options(options);
    Ok(Diff {
      inner: self_reference.share_with(env, |repo| {
        repo
          .inner()
          .code_into(env)?
          .diff_tree_to_workdir_with_index(old_tree.map(|t| t.inner()), Some(&mut diff_options))
          .convert_without_message()
          .code_into(env)
      })?,
      alive: self.alive.clone(),
    })
  }

  #[napi]
  /// Create a diff between two trees inside this repository.
  ///
  /// The `old_tree` will be used for the "old_file" side of the delta and the
  /// `new_tree` will be used for the "new_file" side. If `None` is passed for
  /// either tree, an empty tree is used for that side.
  ///
  /// Combined with `treebuilder()` + `blob()`, two arbitrary strings can be
  /// diffed without a workdir (like `git diff --no-index`): write each string
  /// to a blob, put each blob in a single-entry tree via `TreeBuilder`, and
  /// diff the two trees.
  pub fn diff_tree_to_tree(
    &self,
    env: Env,
    self_reference: Reference<Repository>,
    old_tree: Option<&Tree>,
    new_tree: Option<&Tree>,
    options: Option<DiffOptions>,
  ) -> napi::Result<Diff> {
    if let Some(t) = old_tree {
      ensure_alive(&t.alive).code_into(env)?;
    }
    if let Some(t) = new_tree {
      ensure_alive(&t.alive).code_into(env)?;
    }
    let mut diff_options = build_diff_options(options);
    Ok(Diff {
      inner: self_reference.share_with(env, |repo| {
        repo
          .inner()
          .code_into(env)?
          .diff_tree_to_tree(
            old_tree.map(|t| t.inner()),
            new_tree.map(|t| t.inner()),
            Some(&mut diff_options),
          )
          .convert_without_message()
          .code_into(env)
      })?,
      alive: self.alive.clone(),
    })
  }

  #[napi]
  /// Create a `TreeBuilder` to construct an in-memory tree.
  ///
  /// The builder edits a single level of a tree (each `insert` filename is one
  /// path component). Pass `source` to start from a copy of an existing tree's
  /// entries, or omit it to start empty. `write()` materializes the builder's
  /// entries into a real tree object in this repository's object database.
  pub fn treebuilder(
    &self,
    env: Env,
    self_reference: Reference<Repository>,
    source: Option<&Tree>,
  ) -> napi::Result<TreeBuilder> {
    if let Some(t) = source {
      ensure_alive(&t.alive).code_into(env)?;
    }
    Ok(TreeBuilder {
      inner: TreeBuilderParent::Repository(self_reference.share_with(env, |repo| {
        repo
          .inner()
          .code_into(env)?
          .treebuilder(source.map(|t| t.inner()))
          .convert_without_message()
          .code_into(env)
      })?),
      alive: self.alive.clone(),
    })
  }

  #[napi]
  /// Create new commit in the repository
  ///
  /// If the `update_ref` is not `None`, name of the reference that will be
  /// updated to point to this commit. If the reference is not direct, it will
  /// be resolved to a direct reference. Use "HEAD" to update the HEAD of the
  /// current branch and make it point to this commit. If the reference
  /// doesn't exist yet, it will be created. If it does exist, the first
  /// parent must be the tip of this branch.
  ///
  /// `parents` is an optional list of parent commit OID hex strings. When it
  /// is `None` or empty a parent-less root commit is created; otherwise each
  /// OID is resolved to a commit and used as a parent (the first parent must
  /// be the current tip of `update_ref`).
  pub fn commit(
    &self,
    update_ref: Option<String>,
    author: &Signature,
    committer: &Signature,
    message: String,
    tree: &Tree,
    parents: Option<Vec<String>>,
  ) -> Result<String> {
    // Guard the argument handles: signatures/tree from a disposed repository
    // would otherwise deref freed git2 state (arg-side use-after-free).
    // `parents` are OID hex strings (not derived handles), so they need no guard.
    ensure_alive(&author.alive)?;
    ensure_alive(&committer.alive)?;
    ensure_alive(&tree.alive)?;
    let parent_commits = parents
      .unwrap_or_default()
      .into_iter()
      .map(|oid| {
        let oid = git2::Oid::from_str(&oid).convert(format!("Invalid OID [{oid}]"))?;
        self
          .inner()?
          .find_commit(oid)
          .convert(format!("Find commit from OID [{oid}] failed"))
      })
      .collect::<Result<Vec<git2::Commit>>>()?;
    let parent_refs = parent_commits.iter().collect::<Vec<&git2::Commit>>();
    self
      .inner()?
      .commit(
        update_ref.as_deref(),
        author.as_ref(),
        committer.as_ref(),
        message.as_str(),
        tree.as_ref(),
        &parent_refs,
      )
      .convert_without_message()
      .map(|oid| oid.to_string())
  }

  #[napi]
  #[allow(clippy::too_many_arguments)]
  /// Asynchronous variant of `commit`, performed off the main thread.
  ///
  /// Resolves with the new commit's OID hex string. Arguments mirror `commit`:
  /// the `author`/`committer` signatures are copied and the `tree` is captured
  /// by OID, so the work can be moved to a worker thread safely.
  ///
  /// Safety: do not use the same `Repository` from the main thread while this
  /// async operation is pending; the underlying git2 handle is not `Sync`.
  pub fn commit_async(
    &self,
    update_ref: Option<String>,
    author: &Signature,
    committer: &Signature,
    message: String,
    tree: &Tree,
    parents: Option<Vec<String>>,
    signal: Option<AbortSignal>,
  ) -> Result<AsyncTask<GitCommitTask>> {
    let repo = self.inner()?;
    // Guard the argument handles at this synchronous read point (they are read
    // on the JS thread below, before the task is spawned). `parents` are OID
    // hex strings (not derived handles), so they need no guard.
    ensure_alive(&author.alive)?;
    ensure_alive(&committer.alive)?;
    ensure_alive(&tree.alive)?;
    Ok(AsyncTask::with_optional_signal(
      GitCommitTask {
        path: repo.path().to_string_lossy().into_owned(),
        open_flags: self.open_flags,
        namespace: repo.namespace().ok().flatten().map(|s| s.to_owned()),
        workdir: repo.workdir().map(|p| p.to_string_lossy().into_owned()),
        update_ref,
        author: author.as_ref().to_owned(),
        committer: committer.as_ref().to_owned(),
        message,
        tree_oid: tree.as_ref().id(),
        parents: parents.unwrap_or_default(),
        code: GitErrorCode::GenericError,
      },
      signal,
    ))
  }

  #[napi]
  /// Get the index (staging area) file for this repository.
  ///
  /// If a custom index has not been set, the default index for the repository
  /// will be returned (the one at `.git/index`).
  pub fn index(&self) -> Result<Index> {
    Ok(Index {
      inner: self.inner()?.index().convert_without_message()?,
      alive: self.alive.clone(),
    })
  }

  #[napi]
  /// Write an in-memory buffer to the object database as a blob and return its
  /// OID hex string.
  pub fn blob(&self, data: Uint8Array) -> Result<String> {
    self
      .inner()?
      .blob(&data)
      .map(|oid| oid.to_string())
      .convert_without_message()
  }

  #[napi]
  /// Read a file from the filesystem and write its content to the object
  /// database as a blob, returning its OID hex string.
  pub fn blob_path(&self, path: String) -> Result<String> {
    self
      .inner()?
      .blob_path(Path::new(&path))
      .map(|oid| oid.to_string())
      .convert_without_message()
  }

  #[napi]
  /// Look up a blob in the repository's object database by its OID hex
  /// string. Throws if the OID is malformed or no such blob exists.
  pub fn find_blob(
    &self,
    oid: String,
    self_ref: Reference<Repository>,
    env: Env,
  ) -> napi::Result<Blob> {
    Ok(Blob {
      inner: BlobParent::Repository(self_ref.share_with(env, |repo| {
        repo
          .inner()
          .code_into(env)?
          .find_blob(
            git2::Oid::from_str(oid.as_str())
              .convert(format!("Invalid OID [{oid}]"))
              .code_into(env)?,
          )
          .convert(format!("Find blob from OID [{oid}] failed"))
          .code_into(env)
      })?),
      alive: self.alive.clone(),
    })
  }

  #[napi]
  /// Create a revwalk that can be used to traverse the commit graph.
  pub fn rev_walk(&self, this_ref: Reference<Repository>, env: Env) -> napi::Result<RevWalk> {
    Ok(RevWalk {
      inner: this_ref.share_with(env, |repo| {
        repo
          .inner()
          .code_into(env)?
          .revwalk()
          .convert_without_message()
          .code_into(env)
      })?,
      alive: self.alive.clone(),
    })
  }

  #[napi]
  /// Last-modified commit time of `filepath` in **milliseconds since the Unix
  /// epoch**. Throws when the merge-skipping walk finds no commit that modified
  /// the path (never added, or touched only by merges). For a `null`-on-missing
  /// `Date`, use `getFileLastModifiedDate`.
  ///
  /// This keeps the raw merge-skipping walk and does NOT apply the merge-only
  /// fallback of `getFileLatestModified`: a file present only via merge commits
  /// (an "evil merge") is treated as untouched and THROWS here, even though
  /// `getFileLatestModified` returns a record for it.
  pub fn get_file_latest_modified_date(&self, filepath: String) -> Result<i64> {
    get_file_modification(self.inner()?, &filepath)
      .convert_without_message()?
      .map(|m| m.committer_time.timestamp_millis())
      .ok_or_else(|| {
        napi::Error::new(
          GitErrorCode::GenericError,
          format!("Failed to get commit for [{filepath}]"),
        )
      })
  }

  #[napi]
  /// Asynchronous variant of `getFileLatestModifiedDate`, computed off the main
  /// thread. Rejects when the merge-skipping walk finds no commit that modified
  /// `filepath` (never added, or touched only by merges).
  pub fn get_file_latest_modified_date_async(
    &self,
    filepath: String,
    signal: Option<AbortSignal>,
  ) -> Result<AsyncTask<GitLatestModifiedDateTask>> {
    let repo = self.inner()?;
    Ok(AsyncTask::with_optional_signal(
      GitLatestModifiedDateTask {
        path: repo.path().to_string_lossy().into_owned(),
        open_flags: self.open_flags,
        namespace: repo.namespace().ok().flatten().map(|s| s.to_owned()),
        workdir: repo.workdir().map(|p| p.to_string_lossy().into_owned()),
        filepath,
        code: GitErrorCode::GenericError,
      },
      signal,
    ))
  }

  #[napi]
  /// Last-modified commit time of `filepath` as a `Date`, or `null` when the
  /// merge-skipping walk finds no commit that modified it (never added, or
  /// touched only by merges; never throws for the missing case). Equals
  /// `FileModification.committerTime` from `getFileLatestModified` EXCEPT for a
  /// file present only via merges: this method keeps the raw merge-skipping walk
  /// and returns `null`, whereas `getFileLatestModified` falls back to the LATEST
  /// merge that changed the file. Only real errors throw (unborn/empty HEAD, corrupt
  /// object, out-of-range timestamp). For milliseconds-since-epoch, use
  /// `getFileLatestModifiedDate`.
  pub fn get_file_last_modified_date(&self, filepath: String) -> Result<Option<DateTime<Utc>>> {
    get_file_modification(self.inner()?, &filepath)
      .convert_without_message()
      .map(|value| value.map(|m| m.committer_time))
  }

  #[napi]
  /// Asynchronous variant of `getFileLastModifiedDate`, computed off the main
  /// thread. Resolves to `null` when the merge-skipping walk finds no commit that
  /// modified `filepath` (never added, or touched only by merges).
  pub fn get_file_last_modified_date_async(
    &self,
    filepath: String,
    signal: Option<AbortSignal>,
  ) -> Result<AsyncTask<GitLastModifiedDateTask>> {
    let repo = self.inner()?;
    Ok(AsyncTask::with_optional_signal(
      GitLastModifiedDateTask {
        path: repo.path().to_string_lossy().into_owned(),
        open_flags: self.open_flags,
        namespace: repo.namespace().ok().flatten().map(|s| s.to_owned()),
        workdir: repo.workdir().map(|p| p.to_string_lossy().into_owned()),
        filepath,
        code: GitErrorCode::GenericError,
      },
      signal,
    ))
  }

  #[napi]
  /// Last commit that modified `filepath` (author/committer identity, summary,
  /// OID), or `null` when no non-merge commit ever recorded a change to the path
  /// AND it is not present at HEAD -- i.e. a path never added, OR one that only
  /// merge commits ever touched and that is absent at HEAD (e.g. deleted by a
  /// merge; see the merge-only note below). A path present (a blob) at HEAD
  /// always resolves.
  ///
  /// Walks history from HEAD newest-first (`Sort::TIME | Sort::TOPOLOGICAL`),
  /// diffing each non-merge commit against its parent under a libgit2 pathspec
  /// (so `filepath` may be a directory or glob that matches a file); merge
  /// commits are skipped when finding the last modification. `committerTime`
  /// equals `getFileLastModifiedDate` EXCEPT for the merge-only fallback below,
  /// where THIS record resolves but the standalone date methods keep the raw
  /// merge-skipping walk (`getFileLastModifiedDate` returns `null`,
  /// `getFileLatestModifiedDate` throws). Only real errors throw (unborn/empty
  /// HEAD, corrupt object, out-of-range timestamp).
  ///
  /// A path present at HEAD that ONLY merge commits ever touched (introduced or
  /// last changed by an "evil merge", so the merge-skipping walk above finds
  /// nothing) FALLS BACK to a record whose flat fields are the LATEST merge that
  /// genuinely changed the path, while `created` is the OLDEST (creating) merge
  /// -- so `commitId === created.commitId` ONLY when a single merge both added
  /// and last-changed the file; a file added by one evil merge and later changed
  /// by another has `commitId` = the later merge and `created.commitId` = the
  /// earlier one. This fallback fires ONLY for a path still PRESENT (a blob) at
  /// HEAD; `null` is returned for a path ABSENT at HEAD -- never added, OR
  /// deleted (even by a merge).
  ///
  /// The result also carries `created`: the commit that FIRST added the file,
  /// from a SEPARATE oldest-first ancestry walk resolving the EXACT
  /// repo-root-relative path (merge commits are included in this walk, a
  /// delete-then-re-add returns the ORIGINAL add, and there is NO
  /// rename-follow). `created` is a FILE's creation: it is left undefined when
  /// `filepath` is a glob, or when the path is a DIRECTORY (a tree entry) or a
  /// submodule (a gitlink) AT HEAD -- even if a FILE of that name existed earlier
  /// in history -- while the flat fields may still resolve via pathspec. A path
  /// that is a file at HEAD, AND a file deleted by an ordinary (non-merge) commit
  /// (absent at HEAD but still yielding a record, present earlier in history),
  /// both still report their ORIGINAL creation commit.
  pub fn get_file_latest_modified(&self, filepath: String) -> Result<Option<FileModification>> {
    get_file_modification_with_created(self.inner()?, &filepath).convert_without_message()
  }

  #[napi]
  /// Asynchronous variant of `getFileLatestModified`, computed off the main
  /// thread. Resolves to `null` under the same condition as the sync method (no
  /// non-merge modification AND absent at HEAD).
  pub fn get_file_latest_modified_async(
    &self,
    filepath: String,
    signal: Option<AbortSignal>,
  ) -> Result<AsyncTask<GitModificationTask>> {
    let repo = self.inner()?;
    Ok(AsyncTask::with_optional_signal(
      GitModificationTask {
        path: repo.path().to_string_lossy().into_owned(),
        open_flags: self.open_flags,
        namespace: repo.namespace().ok().flatten().map(|s| s.to_owned()),
        workdir: repo.workdir().map(|p| p.to_string_lossy().into_owned()),
        filepath,
        code: GitErrorCode::GenericError,
      },
      signal,
    ))
  }

  #[napi(ts_return_type = "Record<string, FileModification | null>")]
  /// Resolve the last commit that modified each of `filepaths` in a single
  /// history walk (early-exits once every path is resolved).
  ///
  /// Unlike the single-file methods, each input is matched by EXACT
  /// repo-root-relative path string, NOT libgit2 pathspec/glob semantics (there
  /// is no glob expansion). A directory (tree) or submodule (gitlink) path is
  /// not a file, and if such a path nonetheless resolves to a present record its
  /// `created` is `undefined` (see below). Every input path is present as a key
  /// in the result; a path maps to `null` under the same condition as
  /// `getFileLatestModified` -- no non-merge commit ever recorded a change to it
  /// AND it is absent at HEAD (never added, OR only merge commits touched it and
  /// it is absent at HEAD, e.g. deleted by a merge; see below). Merge commits are
  /// skipped when finding the last modification; only real errors throw.
  ///
  /// A path present at HEAD that ONLY merge commits ever touched (an "evil
  /// merge", which the merge-skipping walk above misses) FALLS BACK to a record
  /// whose flat fields are the LATEST merge that genuinely changed the path,
  /// while `created` is the OLDEST (creating) merge -- so `commitId ===
  /// created.commitId` ONLY when a single merge both added and last-changed the
  /// file (a file added by one evil merge and later changed by another has
  /// `commitId` = the later merge and `created.commitId` = the earlier one).
  /// This fallback fires ONLY for a path still PRESENT (a blob) at HEAD; a key is
  /// `null` for a path ABSENT at HEAD -- never added, OR deleted (even by a
  /// merge).
  ///
  /// Each present record also carries `created`: the commit that FIRST added
  /// that path, from a SEPARATE oldest-first ancestry walk over the same EXACT
  /// path (merge commits are included in this walk, a delete-then-re-add returns
  /// the ORIGINAL add, and there is NO rename-follow). A present record's
  /// `created` is `undefined` when the exact path is a directory (tree) or
  /// submodule (gitlink) at HEAD; a path deleted by an ordinary (non-merge)
  /// commit (absent at HEAD but still yielding a record) still resolves its
  /// original creation.
  pub fn get_files_latest_modified(&self, filepaths: Vec<String>) -> Result<FileModMap> {
    // Wrap in `FileModMap` so the result object is built with own-property
    // define semantics (a path literally named `__proto__` becomes an own key,
    // not a prototype mutation). The TS type stays `Record<..>` via the
    // `ts_return_type` override above.
    get_files_modification_with_created(self.inner()?, &filepaths)
      .map(FileModMap)
      .convert_without_message()
  }

  #[napi(ts_return_type = "Promise<Record<string, FileModification | null>>")]
  /// Asynchronous variant of `getFilesLatestModified`, computed off the main
  /// thread. Every input path is a key; a path maps to `null` under the same
  /// condition as the sync `getFilesLatestModified` (no non-merge modification
  /// AND absent at HEAD).
  pub fn get_files_latest_modified_async(
    &self,
    filepaths: Vec<String>,
    signal: Option<AbortSignal>,
  ) -> Result<AsyncTask<GitBulkModificationTask>> {
    let repo = self.inner()?;
    Ok(AsyncTask::with_optional_signal(
      GitBulkModificationTask {
        path: repo.path().to_string_lossy().into_owned(),
        open_flags: self.open_flags,
        namespace: repo.namespace().ok().flatten().map(|s| s.to_owned()),
        workdir: repo.workdir().map(|p| p.to_string_lossy().into_owned()),
        filepaths,
        code: GitErrorCode::GenericError,
      },
      signal,
    ))
  }

  #[napi]
  /// List the working-tree and index status of files in the repository.
  ///
  /// Mirrors `git status`. By default untracked files are included and ignored
  /// files are not; pass `options` to tune the scan. Each returned `FileStatus`
  /// decodes the `git2::Status` flags into booleans plus the raw `bits`.
  pub fn statuses(&self, options: Option<StatusOptions>) -> Result<Vec<FileStatus>> {
    collect_statuses(self.inner()?, options)
  }

  #[napi]
  /// Get the status of a single file by its workdir-relative path.
  ///
  /// This is more efficient than scanning the whole tree when only one path is
  /// of interest. Errors (e.g. an ambiguous path) surface as a napi error.
  pub fn status_file(&self, path: String) -> Result<FileStatus> {
    let status = self
      .inner()?
      .status_file(Path::new(&path))
      .convert_without_message()?;
    Ok(status_from_bits(status, Some(path)))
  }

  #[napi]
  /// Asynchronous variant of `statuses`, computed off the main thread.
  pub fn statuses_async(
    &self,
    options: Option<StatusOptions>,
    signal: Option<AbortSignal>,
  ) -> Result<AsyncTask<GitStatusTask>> {
    let repo = self.inner()?;
    Ok(AsyncTask::with_optional_signal(
      GitStatusTask {
        path: repo.path().to_string_lossy().into_owned(),
        open_flags: self.open_flags,
        namespace: repo.namespace().ok().flatten().map(|s| s.to_owned()),
        workdir: repo.workdir().map(|p| p.to_string_lossy().into_owned()),
        options,
        code: GitErrorCode::GenericError,
      },
      signal,
    ))
  }

  #[napi]
  /// Compute the blame for `path`: who last changed each line, as an ordered
  /// list of hunks (contiguous runs of lines sharing one final commit).
  ///
  /// `path` is workdir-relative. Pass `options` to restrict the line/commit
  /// range or enable copy tracking. Each `BlameHunk` is eagerly materialized
  /// so it outlives the underlying libgit2 blame.
  pub fn blame_file(&self, path: String, options: Option<BlameOptions>) -> Result<Vec<BlameHunk>> {
    collect_blame(self.inner()?, &path, options)
  }

  #[napi]
  /// Blame `path` and return only the hunk covering `line_no` (1-based), or
  /// `null` when the line is out of range.
  pub fn blame_line(
    &self,
    path: String,
    line_no: u32,
    options: Option<BlameOptions>,
  ) -> Result<Option<BlameHunk>> {
    blame_single_line(self.inner()?, &path, line_no, options)
  }

  #[napi]
  /// Asynchronous variant of `blame_file`, computed off the main thread.
  pub fn blame_file_async(
    &self,
    path: String,
    options: Option<BlameOptions>,
    signal: Option<AbortSignal>,
  ) -> Result<AsyncTask<GitBlameTask>> {
    let repo = self.inner()?;
    Ok(AsyncTask::with_optional_signal(
      GitBlameTask {
        path: repo.path().to_string_lossy().into_owned(),
        open_flags: self.open_flags,
        namespace: repo.namespace().ok().flatten().map(|s| s.to_owned()),
        workdir: repo.workdir().map(|p| p.to_string_lossy().into_owned()),
        filepath: path,
        options,
        code: GitErrorCode::GenericError,
      },
      signal,
    ))
  }

  #[napi]
  /// Commit (committer) time in **milliseconds since the Unix epoch** of the
  /// earliest commit whose tree contains `filepath`. Throws when no commit in
  /// history contains the path.
  ///
  /// Walks all history from HEAD newest-first (`Sort::TIME | Sort::TOPOLOGICAL`)
  /// and keeps the last-visited commit whose tree contains `filepath` (matched
  /// by exact tree path, not pathspec) — i.e. the oldest containing commit;
  /// merge commits are included in this walk. Rename detection is NOT performed
  /// (no `git log --follow`), so history is not traced across renames. Also
  /// throws on real errors (unborn/empty HEAD, corrupt object, out-of-range
  /// timestamp).
  pub fn get_file_created_date(&self, filepath: String) -> Result<i64> {
    get_file_created_date(self.inner()?, &filepath)
      .convert_without_message()?
      .map(|d| d.timestamp_millis())
      .ok_or_else(|| {
        napi::Error::new(
          GitErrorCode::GenericError,
          format!("Failed to get created date for [{filepath}]"),
        )
      })
  }

  #[napi]
  /// Asynchronous variant of `getFileCreatedDate`, computed off the main thread.
  /// Rejects when no commit in history contains `filepath`.
  pub fn get_file_created_date_async(
    &self,
    filepath: String,
    signal: Option<AbortSignal>,
  ) -> Result<AsyncTask<GitCreatedDateTask>> {
    let repo = self.inner()?;
    Ok(AsyncTask::with_optional_signal(
      GitCreatedDateTask {
        path: repo.path().to_string_lossy().into_owned(),
        open_flags: self.open_flags,
        namespace: repo.namespace().ok().flatten().map(|s| s.to_owned()),
        workdir: repo.workdir().map(|p| p.to_string_lossy().into_owned()),
        filepath,
        code: GitErrorCode::GenericError,
      },
      signal,
    ))
  }
}

#[napi(object)]
/// A single tag visited during `Repository.tagForeach`.
pub struct TagForeachItem {
  /// The tag's OID as a 40-char hex string.
  pub id: String,
  /// The tag's raw reference name (e.g. `refs/tags/v1.0.0`) as bytes, since it
  /// is not guaranteed to be valid UTF-8.
  pub name_bytes: Buffer,
}

/// Translate the JS-facing `DiffOptions` into a configured `git2::DiffOptions`.
pub(crate) fn build_diff_options(options: Option<DiffOptions>) -> git2::DiffOptions {
  let mut diff_options = git2::DiffOptions::default();
  if let Some(options) = options
    && options.show_unmodified.unwrap_or(false)
  {
    // libgit2's `SHOW_UNMODIFIED` only affects formatted output and only for
    // unmodified entries that are already part of the diff; on its own it never
    // adds them. To make unmodified files actually observable (e.g. via
    // `Diff.deltas()`) we must also turn on `INCLUDE_UNMODIFIED`, which is what
    // pulls those records into the diff in the first place.
    diff_options.include_unmodified(true);
    diff_options.show_unmodified(true);
  }
  diff_options
}

/// Run a status scan and eagerly materialize the borrowed `Statuses<'repo>`
/// into owned `FileStatus` values so nothing referencing the repository escapes.
fn collect_statuses(
  repo: &git2::Repository,
  options: Option<StatusOptions>,
) -> Result<Vec<FileStatus>> {
  let mut opts = build_status_opts(options)?;
  let statuses = repo.statuses(Some(&mut opts)).convert_without_message()?;
  Ok(
    statuses
      .iter()
      .map(|entry| {
        let path = entry.path().ok().map(|p| p.to_owned());
        status_from_bits(entry.status(), path)
      })
      .collect(),
  )
}

fn get_file_created_date(
  repo: &git2::Repository,
  filepath: &str,
) -> std::result::Result<Option<DateTime<Utc>>, git2::Error> {
  // TODO: Add rename detection support using git2::DiffFindOptions for full `git log --follow` semantics
  let mut rev_walk = repo.revwalk()?;
  rev_walk.push_head()?;
  // Sort::TIME | Sort::TOPOLOGICAL (newest-first): the walk overwrites the
  // recorded time for each commit that still contains the file, so the last
  // one visited -- the oldest containing commit -- is the creation commit.
  rev_walk.set_sorting(git2::Sort::TIME | git2::Sort::TOPOLOGICAL)?;
  let path = PathBuf::from(filepath);

  let mut earliest_commit_time: Option<DateTime<Utc>> = None;

  // Traverse all commits to find the earliest one that contains the file
  for oid in rev_walk.by_ref() {
    // Propagate revwalk iterator + object-read failures; only a genuine
    // "file absent from this commit" (NotFound) is a non-error skip.
    let oid = oid?;
    let commit = repo.find_commit(oid)?;
    let tree = commit.tree()?;
    // Check if the file exists in this commit's tree.
    match tree.get_path(&path) {
      // Present: record its time. Newest-first order means the last write wins,
      // i.e. the oldest containing commit (the creation commit).
      Ok(_entry) => {
        earliest_commit_time = Some(time_to_date(commit.time().seconds())?);
      }
      // Absent from this commit's tree: not an error, keep walking.
      Err(e) if e.code() == git2::ErrorCode::NotFound => {}
      // Any other lookup error is real and must propagate.
      Err(e) => return Err(e),
    }
  }

  Ok(earliest_commit_time)
}
