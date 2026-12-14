//! Bounded, world-local path worker scheduler for native game clients.
//!
//! Unity Pathfinder.Update launches at most ConfigData.MaxThreads background
//! searches, applies finished results on the main thread, and defers a dirty
//! static-layer rebuild until active search workers have completed. This
//! scheduler retains those boundaries while giving each worker reusable
//! NavigationSearch scratch arrays and an immutable per-fixed-frame
//! clearance snapshot. The headless RL runner may continue to use the
//! deterministic synchronous NavigationRuntime API without spawning threads.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::combat_world::{CombatWorld, CombatWorldError};
use crate::navigation::{NavigationError, NavigationGrid};
use crate::navigation_clearance::NavigationSearchSnapshot;
use crate::navigation_requests::{NavigationCompletion, NavigationRequest};
use crate::navigation_runtime::{NavigationMapFrame, NavigationRuntime};
use crate::navigation_search::{NavigationPath, NavigationSearch, NavigationSearchWork};

const UNITY_SEARCH_TIME_LIMIT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub enum NavigationSchedulerError {
    InvalidWorkerCount,
    InvalidMap(NavigationError),
    World(CombatWorldError),
    Spawn(std::io::Error),
    WorkerUnavailable,
    WorkerPanicked,
    WorkerProtocol,
}

impl From<NavigationError> for NavigationSchedulerError {
    fn from(error: NavigationError) -> Self { Self::InvalidMap(error) }
}

impl From<CombatWorldError> for NavigationSchedulerError {
    fn from(error: CombatWorldError) -> Self { Self::World(error) }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NavigationSchedulerStep {
    pub launched: usize,
    pub completed: usize,
    pub applied: usize,
    pub requeued: usize,
    pub stale_static_results_requeued: usize,
    pub pre_restore_results_discarded: usize,
    /// Jobs launched with updated animated terrain while an older search ran.
    pub animated_static_overlap_launches: usize,
    pub redirected: usize,
    pub discarded: usize,
    pub busy_workers: usize,
    pub clearance_refreshed: bool,
    pub waiting_for_static_rebuild: bool,
    /// Work and wall time of searches completed in this scheduler pump.
    /// The latter measures worker time, not main-thread stall or elapsed
    /// wall time across all parallel workers.
    pub search_work: NavigationSearchWork,
    pub search_elapsed: Duration,
    pub longest_search: Duration,
}

struct Job {
    request: NavigationRequest,
    frame: NavigationMapFrame,
    clearance: Arc<NavigationSearchSnapshot>,
}

enum Command {
    Search(Job),
    Shutdown,
}

enum Outcome {
    Completed(Result<Option<NavigationPath>, NavigationError>),
    Panicked,
}

struct Reply {
    worker_index: usize,
    request: NavigationRequest,
    outcome: Outcome,
    work: NavigationSearchWork,
    search_elapsed: Duration,
}

#[derive(Clone, Copy)]
struct RunningJob {
    request: NavigationRequest,
    static_revision: u64,
    recovery_generation: u64,
}

struct Worker {
    sender: mpsc::SyncSender<Command>,
    thread: Option<JoinHandle<()>>,
    running: Option<RunningJob>,
    alive: bool,
}

pub struct NavigationScheduler {
    grid: NavigationGrid,
    workers: Vec<Worker>,
    replies: mpsc::Receiver<Reply>,
    clearance_snapshot: Option<Arc<NavigationSearchSnapshot>>,
    snapshot_frame: Option<(u64, u64)>,
    snapshot_moving_asteroids_present: Option<bool>,
    snapshot_static_identity: Option<(u64, u64)>,
    pending_static_rebuild: bool,
}

impl NavigationScheduler {
    /// The Level chooses how many CPU workers to dedicate to pathfinding.
    /// The explicit upper bound prevents accidental unbounded thread
    /// creation in multi-arena servers.
    pub fn new(grid: NavigationGrid, worker_count: usize) -> Result<Self, NavigationSchedulerError> {
        if !(1..=128).contains(&worker_count) {
            return Err(NavigationSchedulerError::InvalidWorkerCount);
        }
        let (results_tx, replies) = mpsc::channel::<Reply>();
        let mut scheduler = Self {
            grid,
            workers: Vec::with_capacity(worker_count),
            replies,
            clearance_snapshot: None,
            snapshot_frame: None,
            snapshot_moving_asteroids_present: None,
            snapshot_static_identity: None,
            pending_static_rebuild: true,
        };
        for index in 0..worker_count {
            // Create all potentially fallible search arrays on the owning
            // thread, so worker initialization errors are never hidden.
            let mut search = NavigationSearch::new(grid)?;
            let (sender, receiver) = mpsc::sync_channel::<Command>(1);
            let completed = results_tx.clone();
            let handle = thread::Builder::new()
                .name(format!("bees-navigation-{index}"))
                .spawn(move || {
                    while let Ok(command) = receiver.recv() {
                        let Command::Search(job) = command else { break };
                        let started = Instant::now();
                        let outcome = match catch_unwind(AssertUnwindSafe(|| {
                            solve_job(&mut search, &job)
                        })) {
                            Ok(result) => Outcome::Completed(result),
                            Err(_) => Outcome::Panicked,
                        };
                        let search_elapsed = started.elapsed();
                        let panicked = matches!(&outcome, Outcome::Panicked);
                        let work = if panicked { NavigationSearchWork::default() }
                            else { search.last_work() };
                        if completed.send(Reply {
                            worker_index: index,
                            request: job.request,
                            outcome, work, search_elapsed,
                        }).is_err() {
                            break;
                        }
                        if panicked { break; }
                    }
                })
                .map_err(NavigationSchedulerError::Spawn)?;
            scheduler.workers.push(Worker {
                sender, thread: Some(handle),
                running: None, alive: true,
            });
        }
        Ok(scheduler)
    }

    pub fn busy_workers(&self) -> usize {
        self.workers.iter().filter(|worker| worker.running.is_some()).count()
    }

    fn drain_completed(
        &mut self,
        world: &mut CombatWorld,
        step: &mut NavigationSchedulerStep,
    ) -> Result<(), NavigationSchedulerError> {
        loop {
            let reply = match self.replies.try_recv() {
                Ok(reply) => reply,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(NavigationSchedulerError::WorkerUnavailable);
                }
            };
            let worker = self.workers.get_mut(reply.worker_index)
                .ok_or(NavigationSchedulerError::WorkerProtocol)?;
            let Some(running) = worker.running else {
                return Err(NavigationSchedulerError::WorkerProtocol);
            };
            if running.request != reply.request {
                return Err(NavigationSchedulerError::WorkerProtocol);
            }
            worker.running = None;
            if running.recovery_generation != world.navigation_recovery_generation() {
                // The restored world can contain the same request identity.
                // Retire only this worker's slot and leave the restored owner alone.
                if matches!(&reply.outcome, Outcome::Panicked) {
                    worker.alive = false;
                }
                step.pre_restore_results_discarded += 1;
                continue;
            }
            let static_geometry_current = running.static_revision == world.static_navigation_revision();
            step.completed += 1;
            step.search_work.merge(reply.work);
            step.search_elapsed += reply.search_elapsed;
            step.longest_search = step.longest_search.max(reply.search_elapsed);
            match reply.outcome {
                Outcome::Completed(Ok(path)) => {
                    match world.complete_path_job_with_static_validity(
                        reply.request, path, static_geometry_current,
                    )? {
                        NavigationCompletion::Accepted { .. } => step.applied += 1,
                        NavigationCompletion::Requeued { .. } => {
                            step.requeued += 1;
                            step.stale_static_results_requeued += usize::from(!static_geometry_current);
                        }
                        NavigationCompletion::Redirected => step.redirected += 1,
                        NavigationCompletion::Discarded => step.discarded += 1,
                    }
                }
                Outcome::Completed(Err(error)) => {
                    world.abandon_path_job(reply.request);
                    return Err(error.into());
                }
                Outcome::Panicked => {
                    worker.alive = false;
                    world.abandon_path_job(reply.request);
                    return Err(NavigationSchedulerError::WorkerPanicked);
                }
            }
        }
        Ok(())
    }

    /// Call on the world's owning thread, after physics moves obstacles
    /// for this fixed frame. All completed worker results are handled before
    /// allocating fresh slots, exactly like Unity Pathfinder.Update.
    ///
    /// Structural static changes retain the source rebuild barrier. For
    /// moving asteroids and animated static poses, fresh jobs use a new
    /// immutable snapshot while older tasks finish on theirs.
    pub fn pump(
        &mut self,
        world: &mut CombatWorld,
        runtime: &mut NavigationRuntime,
        fixed_frame: u64,
        static_geometry_revision: u64,
        static_geometry_dirty: bool,
        collision_asteroids_enabled: bool,
    ) -> Result<NavigationSchedulerStep, NavigationSchedulerError> {
        if runtime.clearance().grid() != self.grid {
            return Err(NavigationError::InvalidMap.into());
        }
        // Presence of static obstacles does NOT mean they change each
        // frame. Re-rasterizing on presence made a large map wait for all
        // workers after every step even though its geometry was unchanged.
        // World-owned revision tracks admission; the caller also detects
        // animated static shapes and invalidated navigation workspaces.
        let geometry_epoch = world.navigation_geometry_epoch();
        let snapshot_frame = (fixed_frame, geometry_epoch);
        let animated_static_changed = world.has_moving_static_navigation_obstacles() &&
            self.snapshot_frame.is_none_or(|(_, epoch)| epoch != geometry_epoch);
        let recovery_generation = world.navigation_recovery_generation();
        let static_identity = (static_geometry_revision, recovery_generation);
        if self.snapshot_static_identity != Some(static_identity) ||
            static_geometry_dirty && (!animated_static_changed ||
                runtime.world_static_revision() != Some(static_geometry_revision))
        {
            self.pending_static_rebuild = true;
        }
        let mut step = NavigationSchedulerStep::default();
        self.drain_completed(world, &mut step)?;

        // If a worker unexpectedly exited outside the search unwind guard,
        // its owner must not remain busy forever. A second drain avoids
        // racing a reply sent just before the worker thread exited.
        if self.workers.iter().any(|worker|
            worker.alive && worker.thread.as_ref().is_some_and(|t| t.is_finished())) {
            self.drain_completed(world, &mut step)?;
            for worker in &mut self.workers {
                if worker.alive &&
                    worker.thread.as_ref().is_some_and(|t| t.is_finished()) {
                    worker.alive = false;
                    if let Some(running) = worker.running.take() {
                        if running.recovery_generation == recovery_generation {
                            world.abandon_path_job(running.request);
                            return Err(NavigationSchedulerError::WorkerUnavailable);
                        }
                        step.pre_restore_results_discarded += 1;
                    }
                }
            }
        }

        if self.pending_static_rebuild && self.workers.iter().any(|worker|
            worker.running.is_some_and(|job| job.recovery_generation == recovery_generation))
        {
            step.busy_workers = self.busy_workers();
            step.waiting_for_static_rebuild = true;
            return Ok(step);
        }

        let has_idle = self.workers.iter().any(|worker|
            worker.alive && worker.running.is_none());
        if !has_idle || !world.has_waiting_path_jobs() {
            step.busy_workers = self.busy_workers();
            if step.busy_workers == 0 && world.has_waiting_path_jobs() {
                return Err(NavigationSchedulerError::WorkerUnavailable);
            }
            return Ok(step);
        }

        // A static-only map is identical across fixed frames, even when
        // asteroid collision is configured but the world has no live
        // CollisionAsteroids. Detect arrivals/departures from the actual
        // canonical world, not a stale second obstacle registry.
        let moving_asteroids_present = collision_asteroids_enabled &&
            world.dynamic_navigation_asteroids().next().is_some();
        if self.clearance_snapshot.is_none() ||
            (moving_asteroids_present && self.snapshot_frame != Some(snapshot_frame)) ||
            self.snapshot_moving_asteroids_present != Some(moving_asteroids_present) ||
            animated_static_changed || self.pending_static_rebuild
        {
            let refresh_static = static_geometry_dirty || world.static_navigation_needs_refresh(runtime);
            world.refresh_world_navigation(runtime, refresh_static, collision_asteroids_enabled)?;
            // A prior frame's buffer can be overwritten only when no
            // in-flight worker still holds that immutable snapshot. Most
            // short searches have finished by the next dispatch; retain
            // their allocation instead of cloning a full grid each time.
            if let Some(reusable) = self.clearance_snapshot.as_mut()
                .and_then(Arc::get_mut)
            {
                runtime.clearance().refresh_search_snapshot(reusable);
            } else {
                self.clearance_snapshot = Some(Arc::new(
                    runtime.clearance().search_snapshot()
                ));
            }
            self.snapshot_frame = Some(snapshot_frame);
            self.snapshot_moving_asteroids_present = Some(moving_asteroids_present);
            self.pending_static_rebuild = false;
            self.snapshot_static_identity = Some(static_identity);
            step.clearance_refreshed = true;
        }
        let snapshot = self.clearance_snapshot.as_ref()
            .expect("snapshot created when workers can launch");
        let frame = runtime.map_frame();
        let static_revision = world.static_navigation_revision();
        let overlapping_pose_update = animated_static_changed && self.busy_workers() > 0;
        for worker in &mut self.workers {
            if !worker.alive || worker.running.is_some() { continue; }
            let Some(request) = world.claim_next_path_job() else { break };
            let command = Command::Search(Job {
                request,
                frame,
                clearance: Arc::clone(snapshot),
            });
            if worker.sender.try_send(command).is_err() {
                worker.alive = false;
                world.abandon_path_job(request);
                return Err(NavigationSchedulerError::WorkerUnavailable);
            }
            worker.running = Some(RunningJob { request, static_revision, recovery_generation });
            step.launched += 1;
            step.animated_static_overlap_launches += usize::from(overlapping_pose_update);
        }
        step.busy_workers = self.busy_workers();
        if step.busy_workers == 0 && world.has_waiting_path_jobs() {
            return Err(NavigationSchedulerError::WorkerUnavailable);
        }
        Ok(step)
    }
}

fn solve_job(
    search: &mut NavigationSearch,
    job: &Job,
) -> Result<Option<NavigationPath>, NavigationError> {
    let from = job.frame.world_to_level(job.request.start);
    let to = job.frame.world_to_level(job.request.destination);
    let deadline = Instant::now().checked_add(UNITY_SEARCH_TIME_LIMIT);
    let mut result = search.find_level_path_until(
        job.clearance.as_ref(),
        from,
        to,
        job.request.ship_clearance,
        deadline,
    )?;
    if let Some(ref mut path) = result {
        for point in &mut path.points {
            *point = job.frame.level_to_world(*point);
            if !point.is_finite() {
                return Err(NavigationError::NonFiniteMapTransform);
            }
        }
    }
    Ok(result)
}

impl Drop for NavigationScheduler {
    fn drop(&mut self) {
        let mut joins = Vec::with_capacity(self.workers.len());
        for mut worker in self.workers.drain(..) {
            // The channel can still be full if a submitted task has not
            // been received yet. Dropping the last sender *before* joining
            // ensures recv() eventually sees disconnection even when the
            // nonblocking shutdown message could not be queued.
            let _ = worker.sender.try_send(Command::Shutdown);
            drop(worker.sender);
            if let Some(handle) = worker.thread.take() {
                joins.push(handle);
            }
        }
        for handle in joins {
            let _ = handle.join();
        }
    }
}
