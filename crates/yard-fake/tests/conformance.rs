//! The conformance suite, every group, against the fake: the fake keeps the contract, and the
//! suite is checked against something before it meets a real Yard.

use yard_conformance::{Filter, Outcome, Target, run};
use yard_fake::{Config, Fake};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_fake_passes_the_conformance_suite() {
    let fake = Fake::start(Config::example()).await.expect("the fake starts");
    let report = run(Target::fake(&fake.api_url(), &fake.control_url()), &Filter { slow: true, ..Filter::default() }).await;
    println!("{report}");
    let skipped: Vec<_> = report.results.iter().filter(|r| matches!(r.outcome, Outcome::Skipped(_))).map(|r| r.id.as_str()).collect();
    assert!(skipped.is_empty(), "the fake has every hook, so nothing is skipped: {skipped:?}");
    let failed: Vec<_> = report.failed().iter().map(|r| r.id.as_str()).collect();
    assert!(failed.is_empty(), "{} cases failed: {failed:?}", failed.len());
}
