use std::cell::RefCell;
use std::path::Path;
use std::path::PathBuf;
use std::slice::from_ref;
use std::sync::Arc;
use std::time::Duration;

use aether_path::FilePath;
use oak_db::DbInputs;
use oak_db::OakDatabase;
use oak_db::RBuild;
use oak_help::HelpCache;
use oak_help::HelpJob;
use oak_help::InstalledPackage;
use oak_lsp::handlers::PendingIds;
use oak_lsp::main_loop::Event;
use oak_lsp::state::WorldState;
use oak_lsp::tests::utils::insert_file;
use oak_scan::DbScan;
use oak_scan::list_libraries;
use stdext::panic::test_boundary;
use tokio::sync::mpsc::unbounded_channel;
use tokio::time::Instant;
use tower_lsp_server::ls_types::HoverParams;
use url::Url;

use super::Demand;
use super::DemandEvent;
use super::HelpEvent;
use super::HelpRenderer;
use super::HelpSchedule;
use super::Launcher;
use super::Origin;
use super::QueuedJob;
use super::QueuedRender;
use super::Running;
use super::Timer;
use super::Waiter;
use super::Waiting;
use super::job_r;
use crate::help::hover_job;
use crate::tests::TestEvent;
use crate::tests::TestHost;
use crate::tests::position;
use crate::tests::write_wanted_library;

#[test]
fn test_full_pool_admits_demand_before_prefetch() {
    let dir = tempfile::tempdir().unwrap();
    let env = OakDatabase::new().default_environment();
    let path = FilePath::from_path_buf(dir.path().join("script.R")).unwrap();
    let job = |version| QueuedJob {
        job: help_job(dir.path(), version),
        path: path.clone(),
        environment: env,
        origin: Origin::Prefetch { selected: None },
        r: PathBuf::from("R"),
    };
    let mut schedule = HelpSchedule::default();
    let running_a = job("1.0").job.id();
    let running_b = job("2.0").job.id();
    schedule.running.extend([
        (
            running_a.clone(),
            Running::new(&job("1.0").job, Path::new("R")),
        ),
        (running_b, Running::new(&job("2.0").job, Path::new("R"))),
    ]);
    schedule.prefetch.push_back(job("3.0"));

    let demand = job("4.0");
    let id = demand.job.id();
    assert!(schedule.queue_demand(&id, demand.clone(), None));
    assert!(schedule.queue_demand(&id, demand.clone(), None));
    assert!(schedule.queue_demand(&running_a, job("1.0"), None));
    assert_eq!(schedule.demand.len(), 1);
    assert_eq!(schedule.next_job(true), None);

    assert!(schedule.finish(&running_a, true).is_empty());
    assert_eq!(
        schedule.next_job(true),
        Some(QueuedRender::Demand(Demand {
            id: id.clone(),
            origins: vec![(demand, None)]
        }))
    );
    schedule
        .running
        .insert(id, Running::new(&job("4.0").job, Path::new("R")));
    assert_eq!(schedule.next_job(true), None);
    assert_eq!(schedule.prefetch.len(), 1);
}

#[tokio::test]
async fn test_finished_defers_prefetch_behind_demand_already_in_the_event_queue() {
    let dir = tempfile::tempdir().unwrap();
    let cache = Arc::new(HelpCache::open_in(dir.path().join("cache")).unwrap());
    let renderer = HelpRenderer::new(cache, PathBuf::from("R"));
    let (events, mut receiver) = unbounded_channel::<Event<TestHost>>();
    let admit_prefetch = || {
        events
            .send(Event::Host(TestEvent::Help(HelpEvent::AdmitPrefetch)))
            .is_ok()
    };
    let launcher = Launcher::new(&admit_prefetch, &|_, _| false);
    let env = OakDatabase::new().default_environment();
    let job = |version| QueuedJob {
        job: help_job(dir.path(), version),
        path: FilePath::from_path_buf(dir.path().join("script.R")).unwrap(),
        environment: env,
        origin: Origin::Prefetch { selected: None },
        r: PathBuf::from("R"),
    };
    let [a, b, c, d] = [job("1.0"), job("2.0"), job("3.0"), job("4.0")];
    let mut schedule = HelpSchedule::default();
    schedule.running.extend([
        (a.job.id(), Running::new(&a.job, Path::new("R"))),
        (b.job.id(), Running::new(&b.job, Path::new("R"))),
    ]);
    schedule.prefetch.push_back(c.clone());
    events
        .send(Event::Host(TestEvent::Help(HelpEvent::Finished(
            a.job.id(),
            true,
        ))))
        .unwrap();
    events
        .send(Event::Host(TestEvent::Help(HelpEvent::Demand(Box::new(
            DemandEvent {
                job: d.clone(),
                waiter: None,
                deadline: Instant::now(),
                _posted: Arc::new(()),
            },
        )))))
        .unwrap();

    let Event::Host(TestEvent::Help(HelpEvent::Finished(id, success))) =
        receiver.try_recv().unwrap()
    else {
        panic!("Expected completion first");
    };
    assert!(schedule.finish(&id, success).is_empty());
    assert!(
        schedule
            .start(&renderer, &launcher, &WorldState::default(), false)
            .is_empty()
    );
    assert_eq!(schedule.prefetch.front(), Some(&c));
    // Even another refresh before the one-shot is received cannot queue a second one.
    schedule.defer_prefetch_admission(&launcher);

    let Event::Host(TestEvent::Help(HelpEvent::Demand(demand))) = receiver.try_recv().unwrap()
    else {
        panic!("Prefetch admission jumped ahead of queued demand");
    };
    let id = demand.job.job.id();
    assert!(schedule.queue_demand(&id, demand.job, None));
    assert!(matches!(
        receiver.try_recv(),
        Ok(Event::Host(TestEvent::Help(HelpEvent::AdmitPrefetch)))
    ));
    schedule.prefetch_admission_received();
    assert_eq!(
        schedule.next_job(true),
        Some(QueuedRender::Demand(Demand {
            id,
            origins: vec![(d, None)]
        }))
    );
    assert_eq!(schedule.prefetch.front(), Some(&c));
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn test_refused_start_returns_waiters_without_running() {
    let _boundary = test_boundary();
    let dir = tempfile::tempdir().unwrap();
    let library = write_wanted_library(dir.path());
    let mut db = OakDatabase::new();
    db.set_library_paths(from_ref(&library));
    let mut world = WorldState::new(db);
    let path = dir.path().join("wanted.R");
    let uri = Url::from_file_path(&path).unwrap();
    insert_file(&mut world, uri.as_str(), "wanted::topic()\n");
    let file_path = FilePath::from_path_buf(path.clone()).unwrap();
    let environment = world
        .open_file(&file_path)
        .unwrap()
        .file()
        .environment(world.db());

    let cache = Arc::new(HelpCache::open_in(dir.path().join("cache")).unwrap());
    let renderer = HelpRenderer::new(Arc::clone(&cache), PathBuf::from("R"));
    let params: HoverParams = serde_json::from_value(position(&path, 0, 9)).unwrap();
    let job = hover_job(&cache, &params, &world).unwrap();
    let id = job.id();

    let reply = PendingIds::for_testing().next_id();
    let key = reply.key();
    let mut schedule = HelpSchedule::default();
    schedule.waiting.insert(key, Waiting {
        job: id.clone(),
        waiter: Waiter::Hover(reply, params),
        deadline: Instant::now() + Duration::from_secs(60),
        #[expect(clippy::disallowed_methods, reason = "An empty task can't panic")]
        _timer: Timer(tokio::spawn(async {})),
    });
    let queued = QueuedJob {
        job,
        path: file_path,
        environment,
        origin: Origin::Prefetch { selected: None },
        r: PathBuf::from("R"),
    };
    assert!(schedule.queue_demand(&id, queued, Some(key)));

    // A stale demand also returns its waiters without running, so record the
    // attempted start to tell refusal apart from stale-job cleanup.
    let attempted = RefCell::new(Vec::new());
    let refuse = |job: HelpJob, _r: PathBuf| {
        attempted.borrow_mut().push(job.id());
        false
    };
    let launcher = Launcher::new(&|| false, &refuse);
    let ready = schedule.start(&renderer, &launcher, &world, false);
    let [Waiter::Hover(answered, _)] = ready.as_slice() else {
        panic!("Expected the hover's waiter");
    };
    assert_eq!(attempted.into_inner(), vec![id]);
    assert_eq!(answered.key(), key);
    assert!(schedule.running.is_empty());
    assert!(schedule.waiting.is_empty());
    assert!(schedule.demand.is_empty());
}

#[test]
fn test_retry_is_bounded_and_requires_later_demand() {
    let dir = tempfile::tempdir().unwrap();
    let job = help_job(dir.path(), "1.0");
    let id = job.id();
    let different_install = help_job(&dir.path().join("other"), "1.0");
    let different_paths = HelpJob::new(job.installed().unwrap().clone(), vec![
        dir.path().join("deps"),
    ]);
    assert_eq!(different_install.id(), id);
    assert_eq!(different_paths.id(), id);
    let mut schedule = HelpSchedule::default();
    assert!(schedule.can_attempt(&id, &job, Path::new("R"), false));
    schedule
        .running
        .insert(id.clone(), Running::new(&job, Path::new("R")));
    assert!(schedule.finish(&id, false).is_empty());
    assert!(!schedule.can_attempt(&id, &job, Path::new("R"), true));

    let allow_retry = |schedule: &mut HelpSchedule| {
        schedule
            .failures
            .get_mut(&id)
            .unwrap()
            .get_mut(&(job.attempt(), PathBuf::from("R")))
            .unwrap()
            .retry_at = Instant::now() - Duration::from_secs(1);
    };
    allow_retry(&mut schedule);
    assert!(!schedule.can_attempt(&id, &job, Path::new("R"), false));
    assert!(schedule.can_attempt(&id, &job, Path::new("R"), true));
    schedule
        .running
        .insert(id.clone(), Running::new(&job, Path::new("R")));
    assert!(schedule.finish(&id, false).is_empty());

    allow_retry(&mut schedule);
    assert!(!schedule.can_attempt(&id, &job, Path::new("R"), true));
    assert!(schedule.can_attempt(&id, &different_install, Path::new("R"), true));
    assert!(schedule.can_attempt(&id, &different_paths, Path::new("R"), true));
    assert!(schedule.can_attempt(&id, &job, Path::new("other-R"), true));
}

/// Failures that cache nothing for a workspace topic, such as timeouts, only
/// delay the next demand, however often they repeat.
#[test]
fn test_uncapped_failures_stay_retryable_and_are_pruned() {
    let dir = tempfile::tempdir().unwrap();
    let job = help_job(dir.path(), "1.0");
    let id = job.id();
    let other = help_job(dir.path(), "2.0");
    let other_id = other.id();
    let uncapped = |job: &HelpJob| Running {
        attempt: (job.attempt(), PathBuf::from("R")),
        capped: false,
    };
    let mut schedule = HelpSchedule::default();

    for _ in 0..4 {
        schedule.running.insert(id.clone(), uncapped(&job));
        assert!(schedule.finish(&id, false).is_empty());
        assert!(!schedule.can_attempt(&id, &job, Path::new("R"), true));
        schedule
            .failures
            .get_mut(&id)
            .unwrap()
            .get_mut(&(job.attempt(), PathBuf::from("R")))
            .unwrap()
            .retry_at = Instant::now() - Duration::from_secs(1);
        assert!(schedule.can_attempt(&id, &job, Path::new("R"), true));
    }

    schedule.running.insert(other_id.clone(), uncapped(&other));
    assert!(schedule.finish(&other_id, false).is_empty());
    assert!(!schedule.failures.contains_key(&id));
    assert!(schedule.failures.contains_key(&other_id));
}

/// A change to the library home environment's R executable invalidates a
/// queued job, even when the library path is unchanged.
#[test]
fn test_installed_job_takes_its_library_homes_build() {
    let _boundary = test_boundary();
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("library");
    std::fs::create_dir_all(&library).unwrap();
    let mut world = WorldState::new(OakDatabase::new());
    let default = world.db().default_environment();
    let resolve = |world: &mut WorldState, r: &str| {
        let libraries = list_libraries(vec![library.clone()]);
        world
            .db_mut()
            .resolve_environment(default, libraries, Some(RBuild::new(r)));
    };
    resolve(&mut world, "pinned-R");

    let job = help_job(&library, "1.0");
    let host_r = Path::new("host-R");
    assert_eq!(job_r(world.db(), &job, host_r), PathBuf::from("pinned-R"));
    let elsewhere = help_job(&dir.path().join("elsewhere"), "1.0");
    assert_eq!(job_r(world.db(), &elsewhere, host_r), host_r);

    let queued = QueuedJob {
        job,
        path: FilePath::from_path_buf(dir.path().join("script.R")).unwrap(),
        environment: default,
        origin: Origin::Prefetch { selected: None },
        r: PathBuf::from("pinned-R"),
    };
    assert!(queued.has_current_r(&world, host_r));
    resolve(&mut world, "other-R");
    assert!(!queued.has_current_r(&world, host_r));
}

fn help_job(library: &Path, version: &str) -> HelpJob {
    let package = InstalledPackage::new(
        library.to_owned(),
        String::from("fixture"),
        String::from(version),
        String::from("R 4.5.0"),
    )
    .unwrap();
    HelpJob::new(package, vec![library.to_owned()])
}
