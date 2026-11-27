use std::path::Path;
use std::time::Duration;

use aether_path::FilePath;
use oak_db::DbInputs;
use oak_db::OakDatabase;
use oak_help::HelpJob;
use oak_help::InstalledPackage;
use tokio::time::Instant;

use super::Demand;
use super::HelpSchedule;
use super::QueuedJob;
use super::QueuedRender;

#[test]
fn test_full_pool_admits_demand_before_prefetch() {
    let dir = tempfile::tempdir().unwrap();
    let env = OakDatabase::new().default_environment();
    let path = FilePath::from_path_buf(dir.path().join("script.R")).unwrap();
    let job = |version| QueuedJob {
        job: help_job(dir.path(), version),
        path: path.clone(),
        environment: env,
        selected: None,
    };
    let mut schedule = HelpSchedule::default();
    let running_a = job("1.0").job.id();
    let running_b = job("2.0").job.id();
    schedule.running.extend([running_a.clone(), running_b]);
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
    schedule.running.insert(id);
    assert_eq!(schedule.next_job(true), None);
    assert_eq!(schedule.prefetch.len(), 1);
}

#[test]
fn test_retry_is_bounded_and_requires_later_demand() {
    let dir = tempfile::tempdir().unwrap();
    let id = help_job(dir.path(), "1.0").id();
    let mut schedule = HelpSchedule::default();
    assert!(schedule.can_attempt(&id, false));
    schedule.running.insert(id.clone());
    assert!(schedule.finish(&id, false).is_empty());
    assert!(!schedule.can_attempt(&id, true));

    schedule.failures.get_mut(&id).unwrap().retry_at = Instant::now() - Duration::from_secs(1);
    assert!(!schedule.can_attempt(&id, false));
    assert!(schedule.can_attempt(&id, true));
    schedule.running.insert(id.clone());
    assert!(schedule.finish(&id, false).is_empty());

    schedule.failures.get_mut(&id).unwrap().retry_at = Instant::now() - Duration::from_secs(1);
    assert!(!schedule.can_attempt(&id, true));
    assert!(schedule.can_attempt(&help_job(dir.path(), "2.0").id(), false));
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
