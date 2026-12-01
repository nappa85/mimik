//! RR-L2 (capacity limits are safety-only, RR-8): page costs once the product caps are gone.
//! Ignored; run in release mode by hand and record the printed `CAPACITY` lines in
//! `docs/results.md`:
//!
//! ```text
//! cargo test --release --lib -- --ignored --nocapture capacity_measure
//! ```
//!
//! The scale is seeded straight into the scratch database with every trigger of the seeded
//! tables dropped for the seed and recreated after it (never through production code): one
//! campaign with 1,024 extra players of 32 sheets of about 4 KiB each, 32 near-1 MiB sheets
//! and 1,024 pending join requests, and 1,024 more campaigns run by the same Master, each with a
//! player, 5 sheets and 12 events (more than the home reads from one campaign) at the same 12
//! times in every campaign: the home's early stop never fires, so every campaign is read (its
//! worst case). Sheet copies
//! keep the template's snapshot JSON (its id and custodian): the listings read only the name. Each page
//! goes through the router; the first request and the median of five more are printed.
use super::{
    fixture, insert_sheet, maximum_definition, prepare_maximum_sheet, router_request, sheet,
};

const PLAYERS: i64 = 1024;
const SHEETS_EACH: i64 = 32;
const CAMPAIGNS: i64 = 1024;
const REQUESTS: i64 = 1024;
/// Sheets and events in each of the Master's other campaigns: more than the home reads per
/// campaign (four edited sheets, 11 events), so every per-campaign read is full.
const SPREAD_SHEETS: i64 = 5;
const EVENTS_EACH: i64 = 12;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "RR-L2 measurement: release mode, by hand"]
async fn capacity_measure_pages_at_scale() {
    let _auth_lock = crate::auth::test_resource_lock().await;
    let _runtime_lock = crate::definitions::TEST_RESOURCE_LOCK.lock().await;
    let (_dir, store, auth, _clock) = fixture().await;
    let version = maximum_definition(&store).await;
    let campaign = store
        .create_campaign(
            auth[1].clone(),
            "Capacity".into(),
            "synthetic-game".into(),
            "first".into(),
        )
        .await
        .unwrap();
    for (who, account) in [(2, 3), (3, 4)] {
        store
            .request_join(auth[who].clone(), campaign)
            .await
            .unwrap();
        store
            .decide_join(auth[1].clone(), campaign, account, 1, true)
            .await
            .unwrap();
    }
    let seed_started = std::time::Instant::now();
    for _ in 0..32 {
        prepare_maximum_sheet(&store, &auth[2], campaign, version).await;
    }
    let mut template = sheet(campaign, 4);
    template.sheet_id = 33;
    template.notes = "n".repeat(4000);
    let template = insert_sheet(&store, auth[3].clone(), template)
        .await
        .sheet_id;
    store
        .run(move |db| {
            seed(db, campaign, template)?;
            Ok(())
        })
        .await
        .unwrap();
    println!("CAPACITY seed {:?}", seed_started.elapsed());
    let app = crate::auth::app(store.clone()).await.unwrap();
    let pages = [
        ("home (Master)", &auth[1], "/".to_owned()),
        ("directory", &auth[1], "/campaigns".to_owned()),
        (
            "campaign: roster, requests, sheet list (Master)",
            &auth[1],
            format!("/campaigns/{campaign}"),
        ),
        (
            "Master workspace",
            &auth[1],
            format!("/campaigns/{campaign}/master"),
        ),
        (
            "campaign (player)",
            &auth[3],
            format!("/campaigns/{campaign}"),
        ),
        (
            "personal sheet list (32 near-1 MiB)",
            &auth[2],
            "/private-sheets".to_owned(),
        ),
        ("home (player of 32 near-1 MiB)", &auth[2], "/".to_owned()),
    ];
    for (name, who, path) in pages {
        let mut samples = Vec::new();
        let mut bytes = 0;
        for _ in 0..6 {
            let started = std::time::Instant::now();
            let response = router_request(&app, who, &path, None).await;
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 64 * 1024 * 1024)
                .await
                .unwrap();
            samples.push(started.elapsed().as_secs_f64() * 1000.0);
            assert!(status.is_success(), "{name}: {status}");
            bytes = body.len();
        }
        let first = samples[0];
        let mut warm = samples[1..].to_vec();
        warm.sort_by(f64::total_cmp);
        println!(
            "CAPACITY {name}: first {first:.1} ms, warm median {:.1} ms (max {:.1}), {bytes} bytes",
            warm[2], warm[4]
        );
    }
}

/// The seed, in one transaction with the triggers of the seeded tables dropped and recreated.
fn seed(db: &mut rusqlite::Connection, campaign: i64, template: i64) -> rusqlite::Result<()> {
    let tx = db.transaction()?;
    let triggers: Vec<(String, String)> = tx
        .prepare(
            "SELECT name,sql FROM sqlite_schema WHERE type='trigger' AND tbl_name IN
             ('accounts','campaigns','campaign_members','campaign_requests','campaign_events',
              'private_sheets','private_sheet_history','private_sheet_edits')",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (name, _) in &triggers {
        tx.execute_batch(&format!("DROP TRIGGER \"{name}\""))?;
    }
    let first_sheet = 100_000_i64;
    tx.execute_batch(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i<{last_account})
         INSERT INTO accounts(id,login,display_name,state,epoch,verifier)
           SELECT 1000+i,'seed'||i,'Seed player '||i,state,epoch,verifier FROM n, accounts WHERE id=3;
         WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i<{last_player})
         INSERT INTO campaign_members(campaign_id,account_id,revision,state,role)
           SELECT {campaign},1000+i,1,'active','player' FROM n;
         WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i<{last_request})
         INSERT INTO campaign_requests(campaign_id,account_id,revision,state)
           SELECT {campaign},1000+{PLAYERS}+i,1,'pending' FROM n;
         WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i<{last_sheet})
         INSERT INTO private_sheets(id,campaign_id,custodian_id,game_id,edition_id,kind,pin,revision,state,snapshot,hash,is_npc)
           SELECT {first_sheet}+i,campaign_id,1000+i/{SHEETS_EACH},game_id,edition_id,kind,pin,revision,state,snapshot,hash,is_npc
           FROM n, private_sheets WHERE id={template};
         WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i<{last_sheet})
         INSERT INTO private_sheet_history(sheet_id,revision,hash,snapshot,operation,previous_revision,actor_id,actor_epoch,session_digest,occurred_at)
           SELECT {first_sheet}+i,revision,hash,snapshot,operation,previous_revision,1000+i/{SHEETS_EACH},actor_epoch,session_digest,occurred_at+i
           FROM n, private_sheet_history WHERE sheet_id={template};
         INSERT INTO private_sheet_edits(sheet_id,campaign_id,is_npc,revision,edited_at)
           SELECT h.sheet_id,s.campaign_id,s.is_npc,h.revision,h.occurred_at
           FROM private_sheet_history h JOIN private_sheets s ON s.id=h.sheet_id
           WHERE h.sheet_id>={first_sheet} AND h.revision=s.revision;
         WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i<{last_campaign})
         INSERT INTO campaigns(id,creator_id,game_id,edition_id,title,revision)
           SELECT 10000+i,2,'synthetic-game','first','Many '||i,1 FROM n;
         WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i<{last_campaign})
         INSERT INTO campaign_members(campaign_id,account_id,revision,state,role)
           SELECT 10000+i,2,1,'active','master' FROM n;
         WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i<{last_campaign})
         INSERT INTO campaign_members(campaign_id,account_id,revision,state,role)
           SELECT 10000+i,1000+i,1,'active','player' FROM n;
         WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i<{last_spread})
         INSERT INTO private_sheets(id,campaign_id,custodian_id,game_id,edition_id,kind,pin,revision,state,snapshot,hash,is_npc)
           SELECT {spread_sheet}+i,10000+i/{SPREAD_SHEETS},1000+i/{SPREAD_SHEETS},game_id,edition_id,kind,pin,revision,state,snapshot,hash,is_npc
           FROM n, private_sheets WHERE id={template};
         WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i<{last_spread})
         INSERT INTO private_sheet_history(sheet_id,revision,hash,snapshot,operation,previous_revision,actor_id,actor_epoch,session_digest,occurred_at)
           SELECT {spread_sheet}+i,revision,hash,snapshot,operation,previous_revision,1000+i/{SPREAD_SHEETS},actor_epoch,session_digest,occurred_at+i
           FROM n, private_sheet_history WHERE sheet_id={template};
         INSERT INTO private_sheet_edits(sheet_id,campaign_id,is_npc,revision,edited_at)
           SELECT h.sheet_id,s.campaign_id,s.is_npc,h.revision,h.occurred_at
           FROM private_sheet_history h JOIN private_sheets s ON s.id=h.sheet_id
           WHERE h.sheet_id>={spread_sheet} AND h.revision=s.revision;
         WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i<{last_event})
         INSERT INTO campaign_events(campaign_id,actor_id,actor_epoch,target_id,action,occurred_at)
           SELECT 10000+i/{EVENTS_EACH},1000+i/{EVENTS_EACH},1,1000+i/{EVENTS_EACH},'request',1000+i%{EVENTS_EACH} FROM n;",
        last_account = PLAYERS + REQUESTS - 1,
        last_player = PLAYERS - 1,
        last_request = REQUESTS - 1,
        last_sheet = PLAYERS * SHEETS_EACH - 1,
        last_campaign = CAMPAIGNS - 1,
        last_spread = CAMPAIGNS * SPREAD_SHEETS - 1,
        spread_sheet = 200_000,
        last_event = CAMPAIGNS * EVENTS_EACH - 1,
    ))?;
    for (_, sql) in &triggers {
        tx.execute_batch(sql)?;
    }
    tx.commit()
}
