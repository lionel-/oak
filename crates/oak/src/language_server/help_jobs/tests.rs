use std::path::Path;
use std::time::Duration;

use oak_help::HelpJob;
use oak_help::InstalledPackage;
use tokio::time::Instant;

use super::CONCURRENCY;
use super::HelpSchedule;

#[test]
fn test_full_pool_admits_demand_before_prefetch() {
    let dir = tempfile::tempdir().unwrap();
    let job = |version| help_job(dir.path(), version);
    let mut schedule = HelpSchedule::default();
    assert_eq!(CONCURRENCY, 2);
    let running_a = job("1.0").id();
    let running_b = job("2.0").id();
    schedule.running.extend([running_a.clone(), running_b]);
    schedule.prefetch.push_back(job("3.0"));

    let demand = job("4.0");
    let id = demand.id();
    assert!(schedule.queue_demand(&id, demand.clone()));
    assert!(schedule.queue_demand(&id, demand.clone()));
    assert!(schedule.queue_demand(&running_a, job("1.0")));
    assert_eq!(schedule.demand.len(), 1);
    assert_eq!(schedule.next_job(true), None);

    assert!(schedule.finish(&running_a, true).is_empty());
    assert_eq!(schedule.next_job(true), Some((id.clone(), demand, true)));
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
