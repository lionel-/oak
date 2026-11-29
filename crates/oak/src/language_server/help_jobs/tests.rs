use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use aether_path::FilePath;
use oak_db::DbInputs;
use oak_db::OakDatabase;
use oak_help::HelpCache;
use oak_help::HelpJob;
use oak_help::InstalledPackage;
use oak_lsp::main_loop::Event;
use oak_lsp::state::WorldState;
use tokio::sync::mpsc::unbounded_channel;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio::time::timeout;

use super::Demand;
use super::DemandEvent;
use super::HelpEvent;
use super::HelpSchedule;
use super::HelpWorkers;
use super::Origin;
use super::QueuedJob;
use super::QueuedRender;
use super::Running;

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
    };
    let mut schedule = HelpSchedule::default();
    let running_a = job("1.0").job.id();
    let running_b = job("2.0").job.id();
    schedule.running.extend([
        (running_a.clone(), Running::new(&job("1.0").job)),
        (running_b, Running::new(&job("2.0").job)),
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
    schedule.running.insert(id, Running::new(&job("4.0").job));
    assert_eq!(schedule.next_job(true), None);
    assert_eq!(schedule.prefetch.len(), 1);
}

#[tokio::test]
async fn test_finished_defers_prefetch_behind_demand_already_in_the_event_queue() {
    let dir = tempfile::tempdir().unwrap();
    let cache = Arc::new(HelpCache::open_in(dir.path().join("cache")).unwrap());
    let workers = HelpWorkers::new(cache, dir.path().join("unused-r"));
    let (events, mut receiver) = unbounded_channel();
    let (_stop, stopping) = watch::channel(false);
    workers.connect(&events, stopping);
    let env = OakDatabase::new().default_environment();
    let job = |version| QueuedJob {
        job: help_job(dir.path(), version),
        path: FilePath::from_path_buf(dir.path().join("script.R")).unwrap(),
        environment: env,
        origin: Origin::Prefetch { selected: None },
    };
    let [a, b, c, d] = [job("1.0"), job("2.0"), job("3.0"), job("4.0")];
    let mut schedule = HelpSchedule::default();
    schedule.running.extend([
        (a.job.id(), Running::new(&a.job)),
        (b.job.id(), Running::new(&b.job)),
    ]);
    schedule.prefetch.push_back(c.clone());
    events
        .send(Event::Host(HelpEvent::Finished(a.job.id(), true)))
        .unwrap();
    events
        .send(Event::Host(HelpEvent::Demand(Box::new(DemandEvent {
            job: d.clone(),
            waiter: None,
            deadline: Instant::now(),
            _posted: Arc::new(()),
        }))))
        .unwrap();

    let Event::Host(HelpEvent::Finished(id, success)) = receiver.try_recv().unwrap() else {
        panic!("Expected completion first");
    };
    assert!(schedule.finish(&id, success).is_empty());
    assert!(
        schedule
            .start(&workers, None, &WorldState::default(), false)
            .is_empty()
    );
    assert_eq!(schedule.prefetch.front(), Some(&c));
    // Even another refresh before the one-shot is received cannot queue a second one.
    schedule.defer_prefetch_admission(&workers);

    let Event::Host(HelpEvent::Demand(demand)) = receiver.try_recv().unwrap() else {
        panic!("Prefetch admission jumped ahead of queued demand");
    };
    let id = demand.job.job.id();
    assert!(schedule.queue_demand(&id, demand.job, None));
    assert!(matches!(
        receiver.try_recv(),
        Ok(Event::Host(HelpEvent::AdmitPrefetch))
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
    assert!(schedule.can_attempt(&id, &job, false));
    schedule.running.insert(id.clone(), Running::new(&job));
    assert!(schedule.finish(&id, false).is_empty());
    assert!(!schedule.can_attempt(&id, &job, true));

    let allow_retry = |schedule: &mut HelpSchedule| {
        schedule
            .failures
            .get_mut(&id)
            .unwrap()
            .get_mut(&job.attempt())
            .unwrap()
            .retry_at = Instant::now() - Duration::from_secs(1);
    };
    allow_retry(&mut schedule);
    assert!(!schedule.can_attempt(&id, &job, false));
    assert!(schedule.can_attempt(&id, &job, true));
    schedule.running.insert(id.clone(), Running::new(&job));
    assert!(schedule.finish(&id, false).is_empty());

    allow_retry(&mut schedule);
    assert!(!schedule.can_attempt(&id, &job, true));
    assert!(schedule.can_attempt(&id, &different_install, true));
    assert!(schedule.can_attempt(&id, &different_paths, true));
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
        attempt: job.attempt(),
        capped: false,
    };
    let mut schedule = HelpSchedule::default();

    for _ in 0..4 {
        schedule.running.insert(id.clone(), uncapped(&job));
        assert!(schedule.finish(&id, false).is_empty());
        assert!(!schedule.can_attempt(&id, &job, true));
        schedule
            .failures
            .get_mut(&id)
            .unwrap()
            .get_mut(&job.attempt())
            .unwrap()
            .retry_at = Instant::now() - Duration::from_secs(1);
        assert!(schedule.can_attempt(&id, &job, true));
    }

    schedule.running.insert(other_id.clone(), uncapped(&other));
    assert!(schedule.finish(&other_id, false).is_empty());
    assert!(!schedule.failures.contains_key(&id));
    assert!(schedule.failures.contains_key(&other_id));
}

#[tokio::test(start_paused = true)]
async fn test_idle_workers_do_not_post_prefetch_events() {
    let dir = tempfile::tempdir().unwrap();
    let cache = Arc::new(HelpCache::open_in(dir.path().join("cache")).unwrap());
    let workers = HelpWorkers::new(cache, dir.path().join("unused-r"));
    let (events, mut receiver) = unbounded_channel();
    let (stop, stopping) = watch::channel(false);
    workers.connect(&events, stopping);

    assert!(
        timeout(Duration::from_secs(2), receiver.recv())
            .await
            .is_err()
    );

    stop.send_replace(true);
    workers.shutdown().await;
}

#[tokio::test]
async fn test_workers_reject_new_jobs_after_stop_signal() {
    let dir = tempfile::tempdir().unwrap();
    let cache = Arc::new(HelpCache::open_in(dir.path().join("cache")).unwrap());
    let workers = HelpWorkers::new(cache, dir.path().join("unused-r"));
    let (events, _receiver) = unbounded_channel();
    let (stop, stopping) = watch::channel(false);
    workers.connect(&events, stopping);
    stop.send_replace(true);
    assert!(!workers.start(help_job(dir.path(), "1.0"), None));
    workers.shutdown().await;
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
