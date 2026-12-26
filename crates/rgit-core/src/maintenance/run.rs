use crate::{Error, Repository, store::config, transport, write::failpoint};

use super::{
    Storage, boxed, commit_graph,
    gc::{GcGuards, GcOptions, gc, integer},
    pack_refs::pack_refs,
    repack::{Inputs, PackStrategy, RepackOptions},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Task {
    Gc,
    CommitGraph,
    LooseObjects,
    IncrementalRepack,
    PackRefs,
    Prefetch,
}

const TASKS: &[Task] = &[
    Task::Prefetch,
    Task::LooseObjects,
    Task::IncrementalRepack,
    Task::Gc,
    Task::PackRefs,
    Task::CommitGraph,
];

impl Task {
    fn name(self) -> &'static [u8] {
        match self {
            Self::Gc => b"gc",
            Self::CommitGraph => b"commit-graph",
            Self::LooseObjects => b"loose-objects",
            Self::IncrementalRepack => b"incremental-repack",
            Self::PackRefs => b"pack-refs",
            Self::Prefetch => b"prefetch",
        }
    }
}

#[derive(Default)]
pub struct MaintenanceOptions<'a> {
    pub auto: bool,
    pub tasks: &'a [Task],
}

impl Repository {
    pub fn maintenance(
        &self,
        options: &MaintenanceOptions<'_>,
        transport: &transport::Options,
    ) -> Result<(), Error> {
        let mut tasks = Vec::new();
        if options.tasks.is_empty() {
            for &task in TASKS {
                let enabled = setting(self, task, b"enabled")
                    .map(config::boolean)
                    .transpose()?
                    .unwrap_or(task == Task::Gc);
                if enabled {
                    tasks.push(task);
                }
            }
        } else {
            tasks.extend_from_slice(options.tasks);
        }
        let storage = Storage::open(self)?;
        storage.mutation_policy()?;
        storage.deletion_policy(tasks.iter().any(|task| {
            matches!(
                task,
                Task::Gc | Task::LooseObjects | Task::IncrementalRepack
            )
        }))?;
        let guard = crate::write::Advisory::acquire(&storage.objects, b"maintenance")?;
        // Git maintenance uses this sentinel for the full task sequence.
        let git_guard = crate::write::LockFile::acquire_at(
            &storage.objects,
            b"maintenance",
            crate::fsx::FsyncComponent::DerivedMetadata,
        )?;
        failpoint("maintenance.run-locked")?;
        for task in tasks {
            git_guard.confirm_ownership()?;
            guard.confirm_ownership()?;
            if options.auto && !needs_task(&storage, task)? {
                continue;
            }
            match task {
                Task::Gc => gc(
                    &storage,
                    GcOptions {
                        auto: options.auto,
                        ..GcOptions::default()
                    },
                    GcGuards {
                        advisory: &guard,
                        git: Some(&git_guard),
                    },
                )?,
                Task::CommitGraph => {
                    // Git's maintenance task appends a split layer.
                    self.write_commit_graph_with(&super::CommitGraphOptions {
                        split: Some(super::SplitStrategy::Merge),
                        ..Default::default()
                    })?;
                }
                Task::PackRefs => pack_refs(&storage)?,
                Task::Prefetch => transport::prefetch(self, transport).map_err(boxed)?,
                Task::LooseObjects => {
                    let input = Inputs::read(&storage)?;
                    let batch = number(self, task, b"batchsize", 50_000)?;
                    let limit = match batch {
                        0 => usize::MAX,
                        count => usize::try_from(count).map_err(boxed)?,
                    };
                    let selected = input
                        .loose
                        .keys()
                        .filter(|id| !input.is_packed(id))
                        .take(limit)
                        .copied()
                        .collect();
                    let redundant_loose: std::collections::BTreeSet<_> = input
                        .loose
                        .keys()
                        .filter(|id| input.is_packed(id))
                        .copied()
                        .collect();
                    input.run(
                        &storage,
                        RepackOptions {
                            delete: true,
                            ..RepackOptions::default()
                        },
                        &selected,
                        PackStrategy::default(),
                        |id| redundant_loose.contains(&id),
                    )?;
                }
                Task::IncrementalRepack => {
                    let input = Inputs::read(&storage)?;
                    let (batch, ids) = input.incremental_batch();
                    input.run(
                        &storage,
                        RepackOptions {
                            all: true,
                            delete: true,
                            write_midx: true,
                            ..RepackOptions::default()
                        },
                        &ids,
                        PackStrategy {
                            retire_only: Some(&batch),
                            ..PackStrategy::default()
                        },
                        |_| false,
                    )?;
                }
            }
        }
        Ok(())
    }
}

fn needs_task(storage: &Storage<'_>, task: Task) -> Result<bool, Error> {
    let default = match task {
        Task::Gc => return Ok(true),
        Task::CommitGraph | Task::LooseObjects => 100,
        Task::IncrementalRepack => 10,
        Task::PackRefs | Task::Prefetch => 0,
    };
    let threshold = number(storage.repo, task, b"auto", default)?;
    if threshold <= 0 {
        return Ok(threshold < 0);
    }
    Ok(match task {
        Task::CommitGraph => {
            commit_graph::needs_update(storage, usize::try_from(threshold).map_err(boxed)?)?
        }
        Task::LooseObjects => storage.loose()?.len() as i64 >= threshold,
        Task::IncrementalRepack => {
            Inputs::read(storage)?.unindexed_packs(storage.hash)? as i64 >= threshold
        }
        Task::Gc | Task::PackRefs | Task::Prefetch => false,
    })
}

fn setting<'a>(repo: &'a Repository, task: Task, key: &[u8]) -> Option<&'a config::Entry> {
    repo.inner
        .worktree_config()
        .into_iter()
        .chain([repo.inner.config()])
        .find_map(|config| config.get(b"maintenance", Some(task.name()), key))
}

fn number(repo: &Repository, task: Task, key: &[u8], default: i64) -> Result<i64, Error> {
    integer(
        setting(repo, task, key).map(|entry| entry.value.as_deref().unwrap_or_default()),
        default,
    )
}
