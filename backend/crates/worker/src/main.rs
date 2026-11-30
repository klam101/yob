//! Background worker. For now: keeps the job database fresh by checking
//! company job boards and job board APIs on the schedule stored in Postgres.
//! Later also embeddings, fit scoring and document generation.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Context;
use tokio::{sync::Semaphore, task::JoinSet};
use yob_core::{
    config::Config,
    jobs::{Fetcher, discover, feeds, ingest, seed},
    shutdown, telemetry,
};

/// Companies (or discovered boards) checked at once. Per-host rate limits
/// in Redis keep any one job board from being hit too hard.
const SLOTS: usize = 6;
/// Discovered boards verified at once, beside the regular checks.
const VERIFY_SLOTS: usize = 3;
/// Pause when nothing is due. "Check now" in the app waits at most this long.
const IDLE: Duration = Duration::from_secs(15);
const PRUNE_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// How often the title and company suggestions are rebuilt from the jobs.
const SUGGEST_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// Rest between company-facts rounds once every company is up to date.
const FACTS_IDLE: Duration = Duration::from_secs(6 * 60 * 60);

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    telemetry::init();
    let config = Config::from_env()?;

    let db = yob_db::connect(&config.database_url)
        .await
        .context("connecting to Postgres")?;
    yob_db::migrate(&db).await.context("running migrations")?;

    let redis = deadpool_redis::Config::from_url(&config.redis_url)
        .create_pool(Some(deadpool_redis::Runtime::Tokio1))
        .context("creating Redis pool")?;
    let fetcher = Fetcher::new(redis)?;

    let added = seed::seed_companies(&db)
        .await
        .context("seeding companies")?;
    if added > 0 {
        tracing::info!(added, "added seed companies");
    }
    // Apply changed parsing rules to stored jobs, without refetching them.
    let renormalized = ingest::renormalize(&db)
        .await
        .context("re-normalizing stored jobs")?;
    if renormalized > 0 {
        tracing::info!(jobs = renormalized, "re-derived fields of stored jobs");
    }

    feeds::sync(&db, &config.feed_keys)
        .await
        .context("setting up job boards")?;
    let boards: Vec<&str> = feeds::enabled(&config.feed_keys)
        .iter()
        .map(|f| f.as_str())
        .collect();
    tracing::info!(?boards, "job boards enabled");
    if config.feed_keys.usajobs.is_none() {
        tracing::info!("USAJOBS skipped: set USAJOBS_API_KEY and USAJOBS_EMAIL in .env to add it");
    }
    let keys = Arc::new(config.feed_keys.clone());

    // Finds new company boards slowly in the background; progress is saved
    // per page, so stopping it at any point is safe.
    let crawl = tokio::spawn(discover::run_common_crawl(db.clone(), fetcher.clone()));
    // Verifies discovered boards beside the regular checks.
    let verifier = tokio::spawn(discover::run_verifier(
        db.clone(),
        fetcher.clone(),
        VERIFY_SLOTS,
    ));
    // Finds which hiring platform employers' own career sites run on.
    let sites = tokio::spawn(yob_core::jobs::employer_sites::run(
        db.clone(),
        fetcher.clone(),
    ));
    // Company facts from Wikidata for the Company filters: a few hundred
    // companies at a time, then rests once every company is up to date.
    let facts = {
        let (db, fetcher) = (db.clone(), fetcher.clone());
        tokio::spawn(async move {
            loop {
                let rest = match yob_core::jobs::company_facts::refresh(&db, &fetcher, 400).await {
                    Ok((0, _)) => FACTS_IDLE,
                    Ok((checked, matched)) => {
                        tracing::info!(checked, matched, "looked up company facts");
                        Duration::from_secs(60)
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "company facts lookup failed");
                        FACTS_IDLE
                    }
                };
                tokio::time::sleep(rest).await;
            }
        })
    };
    tracing::info!("worker started; checking companies as they come due");

    let stop = shutdown::signal();
    tokio::pin!(stop);
    let mut last_prune: Option<Instant> = None;
    let mut last_suggest: Option<Instant> = None;
    // Each check runs as its own task holding one slot, so a slow board (a
    // large Workday tenant takes minutes) never holds up the others.
    let slots = Arc::new(Semaphore::new(SLOTS));
    let mut running = JoinSet::new();

    loop {
        while running.try_join_next().is_some() {}
        if last_prune.is_none_or(|t| t.elapsed() >= PRUNE_EVERY) {
            match ingest::prune(&db).await {
                Ok(n) => tracing::info!(cleared = n, "pruned old closed jobs"),
                Err(e) => tracing::warn!(error = %e, "prune failed"),
            }
            last_prune = Some(Instant::now());
        }
        if last_suggest.is_none_or(|t| t.elapsed() >= SUGGEST_EVERY) {
            // A few seconds of reading; runs beside the checks.
            let db = db.clone();
            tokio::spawn(async move {
                match yob_core::suggest::rebuild(&db).await {
                    Ok((titles, companies)) => {
                        tracing::info!(titles, companies, "rebuilt type-ahead suggestions")
                    }
                    Err(e) => tracing::warn!(error = %e, "rebuilding suggestions failed"),
                }
            });
            last_suggest = Some(Instant::now());
        }

        let slot = tokio::select! {
            () = &mut stop => break,
            slot = slots.clone().acquire_owned() => slot?,
        };

        // Job boards come first (only a few, rarely due), then companies;
        // spare slots verify discovered boards.
        match feeds::claim_due(&db).await {
            Ok(Some(feed)) => {
                let (db, fetcher, keys) = (db.clone(), fetcher.clone(), keys.clone());
                running.spawn(async move {
                    feeds::check_and_record(&db, &fetcher, &keys, feed).await;
                    drop(slot);
                });
                continue;
            }
            Ok(None) => {}
            Err(e) => tracing::error!(error = %e, "couldn't claim due job boards"),
        }
        match ingest::claim_due(&db, 1).await {
            Ok(mut due) if !due.is_empty() => {
                let company = due.remove(0);
                let (db, fetcher) = (db.clone(), fetcher.clone());
                running.spawn(async move {
                    ingest::check_and_record(&db, &fetcher, &company).await;
                    drop(slot);
                });
                continue;
            }
            Ok(_) => {}
            Err(e) => tracing::error!(error = %e, "couldn't claim due companies"),
        }
        match discover::claim_candidates(&db, 1).await {
            Ok(mut due) if !due.is_empty() => {
                let candidate = due.remove(0);
                let (db, fetcher) = (db.clone(), fetcher.clone());
                running.spawn(async move {
                    discover::verify(&db, &fetcher, &candidate).await;
                    drop(slot);
                });
                continue;
            }
            Ok(_) => {}
            Err(e) => tracing::error!(error = %e, "couldn't claim discovered boards"),
        }

        // Nothing due: free the slot and wait a little.
        drop(slot);
        tokio::select! {
            () = &mut stop => break,
            () = tokio::time::sleep(IDLE) => {}
        }
    }

    // A check cut off here rolls back its transaction; its lease expires and
    // the company is checked again later.
    running.abort_all();
    crawl.abort();
    verifier.abort();
    sites.abort();
    facts.abort();
    tracing::info!("worker stopped");
    Ok(())
}
