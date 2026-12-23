use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use napi::bindgen_prelude::*;
use napi_derive::napi;

use crate::error::IntoNapiError;
use crate::{CodeInto, Result, ensure_alive};

#[napi]
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
/// An enumeration for the possible types of branches.
pub enum BranchType {
  /// A local branch not on a remote.
  Local,
  /// A branch for a remote.
  Remote,
}

impl From<BranchType> for git2::BranchType {
  fn from(value: BranchType) -> Self {
    match value {
      BranchType::Local => git2::BranchType::Local,
      BranchType::Remote => git2::BranchType::Remote,
    }
  }
}

impl From<git2::BranchType> for BranchType {
  fn from(value: git2::BranchType) -> Self {
    match value {
      git2::BranchType::Local => BranchType::Local,
      git2::BranchType::Remote => BranchType::Remote,
    }
  }
}

#[napi]
/// A git branch.
///
/// A branch is a thin wrapper around an underlying reference; the full
/// reference name is available via `reference_name`.
pub struct Branch {
  pub(crate) inner:
    napi::bindgen_prelude::SharedReference<crate::repo::Repository, git2::Branch<'static>>,
  /// Liveness flag shared with the owning `Repository` (see `Repository::alive`).
  /// Guards every method that derefs the underlying `git2::Branch`.
  pub(crate) alive: Arc<AtomicBool>,
}

#[napi]
impl Branch {
  #[napi]
  /// Return the name of the given local or remote branch.
  ///
  /// Returns `None` if the name is not valid utf-8.
  pub fn name(&self) -> Result<Option<String>> {
    ensure_alive(&self.alive)?;
    // `git2::Branch::name()` errors on a non-UTF-8 name, so go through the raw
    // bytes to keep reporting that case as `None`.
    let name = self.inner.name_bytes().convert_without_message()?;
    Ok(std::str::from_utf8(name).ok().map(|name| name.to_owned()))
  }

  #[napi]
  /// Determine if the current local branch is pointed at by HEAD.
  pub fn is_head(&self) -> Result<bool> {
    ensure_alive(&self.alive)?;
    Ok(self.inner.is_head())
  }

  #[napi]
  /// Get the full name of the reference backing this branch
  /// (e.g. `refs/heads/main`).
  ///
  /// Returns `None` if the reference name is not valid utf-8.
  pub fn reference_name(&self) -> Result<Option<String>> {
    ensure_alive(&self.alive)?;
    Ok(self.inner.get().name().ok().map(|name| name.to_owned()))
  }

  #[napi]
  /// Delete an existing branch reference.
  pub fn delete(&mut self) -> Result<()> {
    ensure_alive(&self.alive)?;
    self.inner.delete().convert_without_message()
  }

  #[napi]
  /// Return the reference supporting the remote tracking branch, given a local
  /// branch reference.
  ///
  /// Returns `None` when the branch has no configured upstream.
  pub fn upstream(&self, env: Env) -> napi::Result<Option<Branch>> {
    ensure_alive(&self.alive).code_into(env)?;
    // Probe on the borrowed branch first so we can inspect the real libgit2
    // error code while it is still intact: only a genuine "no upstream
    // configured" (NotFound) collapses to None — every other failure (corrupt
    // refs, unreadable config, I/O) propagates instead of being buried as None.
    // Mirrors the find_branch probe-then-build convention in src/repo.rs.
    if let Err(err) = self.inner.upstream() {
      if err.code() == git2::ErrorCode::NotFound {
        return Ok(None);
      }
      return Err(err)
        .convert("Get upstream branch failed")
        .code_into(env);
    }
    let inner = self.inner.clone(env)?.share_with(env, |branch| {
      branch
        .upstream()
        .convert("Get upstream branch failed")
        .code_into(env)
    })?;
    Ok(Some(Branch {
      inner,
      alive: self.alive.clone(),
    }))
  }

  #[napi]
  /// Return the reference backing this branch as a live `Reference`.
  ///
  /// Branches are direct references, so the resolved direct reference is
  /// returned (e.g. `refs/heads/main`).
  pub fn get(&self, env: Env) -> napi::Result<crate::reference::Reference> {
    ensure_alive(&self.alive).code_into(env)?;
    let inner = self.inner.clone(env)?.share_with(env, |branch| {
      branch
        .get()
        .resolve()
        .convert_without_message()
        .code_into(env)
    })?;
    Ok(crate::reference::Reference {
      inner,
      alive: self.alive.clone(),
    })
  }
}
