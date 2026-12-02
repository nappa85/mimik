use super::{
    Listing, campaign, role,
    snapshots::{self, Pin, PrivateSnapshot},
};
use crate::{
    AppError, Store,
    auth::RequestAuth,
    definitions::{
        WiringStatus,
        private_pin::{self, ImmutablePin},
    },
    hub::Hint,
};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use tokio::sync::OwnedSemaphorePermit;

pub(crate) struct SheetSummary {
    pub id: i64,
    pub name: String,
    pub state: String,
    pub revision: i64,
}
pub(crate) struct HistorySummary {
    pub revision: i64,
    pub operation: String,
    pub actor: String,
    pub occurred_at: i64,
}
/// How a save acknowledges its new revision for a saving Master (owner decision 6, 2026-11-23).
/// A creation always acknowledges revision 1 and is told apart by `sheet_id == 0`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Ack {
    /// The save's base is the revision the page rendered (the full form and the list form):
    /// the new revision is acknowledged.
    Witnessed,
    /// Every other save is rebased onto the live revision L before it reaches the writer, so
    /// its base proves nothing: the new revision is acknowledged only when this Master had
    /// already acknowledged L.
    CompareAndSet,
}

/// What a current Master's sheet page offers for acknowledgement (never set for anyone else).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Seen {
    /// This Master has acknowledged the rendered revision or a later one.
    Opened(i64),
    /// The rendered revision is not acknowledged yet.
    Offer,
}

pub(crate) struct SheetView {
    pub snapshot: PrivateSnapshot,
    /// The create page's classification (`npc=1` on the create URL): this sheet is to be an NPC
    /// sheet. Lives here, never in the snapshot or the form's key set; meaningful only while
    /// `snapshot.sheet_id == 0`, and only a current Master can hold it.
    pub npc: bool,
    /// How a save of this view acknowledges the new revision (see [`Ack`]).
    pub ack: Ack,
    /// A current Master's acknowledgement state of the live revision; read in the final read
    /// boundary of a current page, `None` for history pages, the create page and non-Masters.
    pub seen: Option<Seen>,
    pub immutable: Option<ImmutablePin>,
    pub warning: String,
    pub editable: bool,
    /// History pages only: the change summary against the previous revision (plan D8).
    pub changes: Option<super::history_diff::Changes>,
    /// Catalogues linked by the pinned definition (catalogue plan D11), read in the final
    /// read boundary; empty on the create page (no sheet to read them through) and on history
    /// pages (the routes read the current revision, not a historical pin).
    pub catalogues: Vec<super::catalogue::LinkView>,
    /// Saved rows linked to a catalogue entry (step 3a), read with the links above; empty
    /// wherever those are.
    pub entry_links: super::catalogue::EntryLinks,
    /// Saved unlinked name cells with several or no catalogue match (step 4, rules 3 and 4),
    /// read with the links.
    pub entry_matches: super::catalogue::Matches,
    /// Change notes (assisted sheet slice 1.2): the current note of each live address on a
    /// current page, the revision's notes on a history page, and the notes a save writes.
    pub notes: super::notes::Notes,
}

/// The change summary of history revision `snapshot` against its validated predecessor.
/// Revision N − 1 goes through the same decode, identity, pin and value checks as N; any
/// failure degrades to "unavailable" and never fails the page (plan D8, N-C).
fn changes(
    snapshot: &PrivateSnapshot,
    immutable: Option<&ImmutablePin>,
    previous: Option<Result<snapshots::RawSnapshot, AppError>>,
) -> super::history_diff::Changes {
    use super::history_diff::{Changes, diff};
    let Some(pin) = immutable else {
        return Changes::Unavailable("Change summary unavailable for this sheet.");
    };
    let previous = match previous {
        None => None,
        Some(raw) => {
            let checked = raw
                .and_then(snapshots::RawSnapshot::decode)
                .and_then(|previous| {
                    match_pin(&previous, pin)?;
                    pin.validate_values(&previous.data)?;
                    Ok(previous)
                });
            match checked {
                Ok(previous) => Some(previous),
                Err(_) => {
                    return Changes::Unavailable("Change summary unavailable for this revision.");
                }
            }
        }
    };
    Changes::Summary(diff(previous.as_ref(), snapshot, pin.definition()))
}

#[cfg(test)]
pub(super) static AFTER_PRIVATE_VALIDATION: std::sync::Mutex<
    Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
> = std::sync::Mutex::new(None);

#[cfg(test)]
pub(super) type RecheckHook = Box<dyn FnOnce(&rusqlite::Connection) -> Result<(), AppError> + Send>;
/// Runs once inside a save's `IMMEDIATE` transaction, before the rechecks (tests only).
#[cfg(test)]
pub(super) static BEFORE_SAVE_RECHECK: std::sync::Mutex<Option<RecheckHook>> =
    std::sync::Mutex::new(None);

/// Runs once inside a no-op save's recheck transaction, before the rechecks (tests only).
#[cfg(test)]
pub(super) static BEFORE_UNCHANGED_RECHECK: std::sync::Mutex<Option<RecheckHook>> =
    std::sync::Mutex::new(None);

pub(super) fn match_pin(snapshot: &PrivateSnapshot, pin: &ImmutablePin) -> Result<(), AppError> {
    match &snapshot.pin {
        Pin::Runtime {
            version_id,
            version,
            content_hash,
            schema,
        } if *schema == 1
            && *version_id == pin.raw.id
            && *version == pin.raw.version
            && *content_hash == pin.raw.hash
            && snapshot.game_id == pin.raw.game
            && snapshot.edition_id == pin.raw.edition
            && snapshot.kind == "runtime" =>
        {
            Ok(())
        }
        Pin::Runtime { .. } => Err(AppError::Invalid("Runtime interpretation pin mismatch.")),
    }
}

/// A switch or Undo is bound to the note the page showed (slice 1.3): inside the save's
/// transaction each bound note must still be the current note of its address, and the live
/// value there must still be the note's `after`. Otherwise nothing is written (409).
fn bound_notes_hold(
    tx: &rusqlite::Connection,
    live: &PrivateSnapshot,
    view: &SheetView,
) -> Result<(), AppError> {
    for bound in &view.notes.bound {
        let address = &bound.note.address;
        let pin = view.immutable.as_ref().ok_or(AppError::Conflict)?;
        let current = super::notes::current(tx, live.sheet_id, std::slice::from_ref(address))?;
        let value = super::assist::locate(pin.definition(), &live.data, address)
            .and_then(|located| super::assist::value_at(&located, &live.data));
        if current.get(address) != Some(bound) || value.as_ref() != Some(&bound.note.after) {
            return Err(AppError::Conflict);
        }
    }
    Ok(())
}

/// Which sheets a sheet-list page shows; each variant reads one index range from the cursor
/// (RR-L2 step 2), never the whole table filtered afterwards.
#[derive(Clone, Copy, Debug)]
pub(crate) enum SheetList {
    /// Every sheet the account keeps (`?2` the account), through `private_sheets_personal`.
    Mine,
    /// The account's sheets in one campaign (`?2` the campaign, `?3` the account), through
    /// `private_sheets_custody`.
    MineInCampaign,
    /// Every sheet of one campaign, for its Master (`?2` the campaign): the two classes are two
    /// ranges of `private_sheets_classes`, at most 51 rows each, merged by id.
    Campaign,
}

/// The sheet-list query of a variant; `?1` is the cursor (ids above it), 51 rows at most. Every
/// value comes from the variant's index (`list_name` is the snapshot's name, computed when the
/// index entry is written), so no sheet row and no snapshot is read (RR-L3).
pub(crate) fn sheet_list_sql(list: SheetList) -> String {
    const COLUMNS: &str = "id,list_name,CASE WHEN length(state)<=6 THEN state END,revision";
    let arm = |index: &str, filter: &str| {
        format!(
            "SELECT {COLUMNS} FROM private_sheets INDEXED BY {index} WHERE {filter} ORDER BY id LIMIT 51"
        )
    };
    match list {
        SheetList::Mine => arm("private_sheets_personal", "custodian_id=?2 AND id>?1"),
        SheetList::MineInCampaign => arm(
            "private_sheets_custody",
            "campaign_id=?2 AND custodian_id=?3 AND id>?1",
        ),
        SheetList::Campaign => format!(
            "SELECT * FROM (SELECT * FROM ({}) UNION ALL SELECT * FROM ({})) ORDER BY 1 LIMIT 51",
            arm(
                "private_sheets_classes",
                "campaign_id=?2 AND is_npc=0 AND id>?1"
            ),
            arm(
                "private_sheets_classes",
                "campaign_id=?2 AND is_npc=1 AND id>?1"
            ),
        ),
    }
}

impl Store {
    #[cfg(test)]
    pub(crate) async fn private_list(
        &self,
        auth: RequestAuth,
        campaign_id: Option<i64>,
        after: i64,
    ) -> Result<Vec<SheetSummary>, AppError> {
        Ok(self.private_list_page(auth, campaign_id, after).await?.rows)
    }

    pub(crate) async fn private_list_page(
        &self,
        auth: RequestAuth,
        campaign_id: Option<i64>,
        after: i64,
    ) -> Result<Listing<SheetSummary>, AppError> {
        if after < 0 {
            return Err(AppError::Invalid("Cursor must be nonnegative."));
        }
        self.run_bounded_auth(move |db| {
            let tx = db.transaction()?;
            auth.recheck(&tx)?;
            let is_master = if let Some(id) = campaign_id {
                role(&tx, id, auth.account_id())?.as_deref() == Some("master")
            } else {
                false
            };
            let row = |r: &rusqlite::Row<'_>| {
                Ok(SheetSummary {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    state: r.get(2)?,
                    revision: r.get(3)?,
                })
            };
            let list = match campaign_id {
                None => tx
                    .prepare(&sheet_list_sql(SheetList::Mine))?
                    .query_map(params![after, auth.account_id()], row)?
                    .collect::<Result<Vec<_>, _>>()?,
                Some(id) if is_master => tx
                    .prepare(&sheet_list_sql(SheetList::Campaign))?
                    .query_map(params![after, id], row)?
                    .collect::<Result<Vec<_>, _>>()?,
                Some(id) => tx
                    .prepare(&sheet_list_sql(SheetList::MineInCampaign))?
                    .query_map(params![after, id, auth.account_id()], row)?
                    .collect::<Result<Vec<_>, _>>()?,
            };
            auth.recheck(&tx)?;
            tx.commit()?;
            Ok(Listing::new(list, |row| row.id))
        })
        .await
    }

    pub(crate) async fn private_read(
        &self,
        auth: RequestAuth,
        id: i64,
        history: Option<i64>,
        permit: OwnedSemaphorePermit,
    ) -> Result<(SheetView, OwnedSemaphorePermit), AppError> {
        self.private_read_at(auth, id, history, None, permit)
            .await
            .map(|(view, _, permit)| (view, permit))
    }

    /// The live sheet and, for a per-unit save (slice 1.5a), its revision `base` when
    /// `1 <= base <= live`, both read in one transaction, so a conflict compares the unit's
    /// value at `base` with the value the patch is applied to. `base` itself is decoded and
    /// checked against the pin like the live revision.
    pub(crate) async fn private_read_base(
        &self,
        auth: RequestAuth,
        id: i64,
        base: Option<i64>,
        permit: OwnedSemaphorePermit,
    ) -> Result<(SheetView, Option<PrivateSnapshot>, OwnedSemaphorePermit), AppError> {
        self.private_read_at(auth, id, None, base, permit).await
    }

    async fn private_read_at(
        &self,
        auth: RequestAuth,
        id: i64,
        history: Option<i64>,
        base: Option<i64>,
        permit: OwnedSemaphorePermit,
    ) -> Result<(SheetView, Option<PrivateSnapshot>, OwnedSemaphorePermit), AppError> {
        let admitted_auth = auth.clone();
        let (snapshot,raw,warning,editable,previous,base,permit)=self.run_bounded_auth(move |db|{
            let tx=db.transaction()?;auth.recheck(&tx)?;snapshots::authorize_read(&tx,&auth,id)?;
            let snapshot=snapshots::raw_load(&tx,id,history)?;
            // History pages also read revision N − 1 in the same transaction (plan D8).
            let previous=history.filter(|revision|*revision>1).map(|revision|snapshots::raw_load(&tx,id,Some(revision-1)));
            let base=base.filter(|base|history.is_none()&&(1..=snapshot.identity.revision).contains(base)).map(|base|snapshots::raw_load(&tx,id,Some(base))).transpose()?;
            let editable=if history.is_some(){false}else{match snapshots::authorize_edit(&tx,&auth,&snapshot.identity){Ok(())=>true,Err(AppError::NotFound)=>false,Err(error)=>return Err(error)}};
            let raw=if let Pin::Runtime{version_id,schema:1,..}=snapshot.identity.pin{Some(private_pin::load(&tx,version_id)?)}else{None};
            let warning=if !snapshots::supported(&snapshot.identity){"Unsupported immutable interpretation pin. Retained canonical data is read-only; it has not been reinterpreted.".into()}else if history.is_some(){"Historical revision: a retained read-only snapshot.".into()}else if snapshot.identity.state=="frozen"{"Frozen on departure/removal. Rejoining does not reactivate this sheet.".into()}else if !editable{"Read-only: active custody/current campaign grants and an enabled supervising Master are required to edit.".into()}else{String::new()};
            auth.recheck(&tx)?;tx.commit()?;Ok((snapshot,raw,warning,editable,previous,base,permit))
        }).await?;
        // Immutable definition decoding/compilation is outside the database mutex.
        let (view, base, permit) = tokio::task::spawn_blocking(move || {
            let snapshot = snapshot.decode()?;
            let immutable = raw.map(private_pin::validate).transpose()?;
            let base = base.map(snapshots::RawSnapshot::decode).transpose()?;
            if let Some(pin) = &immutable {
                match_pin(&snapshot, pin)?;
                pin.validate_values(&snapshot.data)?;
                if let Some(base) = &base {
                    match_pin(base, pin)?;
                }
            }
            #[cfg(test)]
            if let Some(hook) = AFTER_PRIVATE_VALIDATION.lock().unwrap().take() {
                hook();
            }
            let changes = history.map(|_| changes(&snapshot, immutable.as_ref(), previous));
            Ok::<_, AppError>((
                SheetView {
                    snapshot,
                    npc: false,
                    ack: Ack::CompareAndSet,
                    seen: None,
                    immutable,
                    warning,
                    editable,
                    changes,
                    catalogues: Vec::new(),
                    entry_links: super::catalogue::EntryLinks::new(),
                    entry_matches: super::catalogue::Matches::new(),
                    notes: super::notes::Notes::default(),
                },
                base,
                permit,
            ))
        })
        .await
        .map_err(|_| AppError::Worker)??;
        let (view, permit) = self
            .private_badge(admitted_auth, view, permit, false, history)
            .await?;
        Ok((view, base, permit))
    }

    #[cfg(test)]
    pub(crate) async fn private_history(
        &self,
        auth: RequestAuth,
        id: i64,
        after: i64,
    ) -> Result<Vec<HistorySummary>, AppError> {
        Ok(self.private_history_page(auth, id, after).await?.rows)
    }

    pub(crate) async fn private_history_page(
        &self,
        auth: RequestAuth,
        id: i64,
        after: i64,
    ) -> Result<Listing<HistorySummary>, AppError> {
        if after < 0 {
            return Err(AppError::Invalid("Cursor must be nonnegative."));
        }
        self.run_campaign(auth.clone(),move |db|{
            let tx=db.transaction()?;auth.recheck(&tx)?;snapshots::authorize_read(&tx,&auth,id)?;
            let rows={let mut q=tx.prepare("SELECT h.revision,h.operation,a.display_name,h.occurred_at FROM private_sheet_history h JOIN accounts a ON a.id=h.actor_id WHERE h.sheet_id=?1 AND h.revision>?2 ORDER BY h.revision LIMIT 51")?;q.query_map(params![id,after],|r|Ok(HistorySummary{revision:r.get(0)?,operation:r.get(1)?,actor:r.get(2)?,occurred_at:r.get(3)?}))?.collect::<Result<Vec<_>,_>>()?};
            auth.recheck(&tx)?;tx.commit()?;Ok(Listing::new(rows,|row|row.revision))
        }).await
    }

    #[cfg(test)]
    pub(crate) async fn private_create_context(
        &self,
        auth: RequestAuth,
        id: i64,
        version: i64,
        permit: OwnedSemaphorePermit,
    ) -> Result<(SheetView, OwnedSemaphorePermit), AppError> {
        self.private_create_context_as(auth, id, (version, false), permit)
            .await
    }

    /// The create context of a player sheet (`npc` false) or of an NPC sheet held by the
    /// requesting current Master (`npc` true); anyone else asking for an NPC sheet is refused
    /// like any other unauthorised request, never given a player sheet instead.
    pub(crate) async fn private_create_context_as(
        &self,
        auth: RequestAuth,
        id: i64,
        (version, npc): (i64, bool),
        permit: OwnedSemaphorePermit,
    ) -> Result<(SheetView, OwnedSemaphorePermit), AppError> {
        let admitted_auth = auth.clone();
        let (snapshot, raw, permit) = self
            .run_bounded_auth(move |db| {
                let tx = db.transaction()?;
                auth.recheck(&tx)?;
                let campaign = campaign(&tx, id)?;
                match role(&tx, id, auth.account_id())?.as_deref() {
                    None => return Err(AppError::NotFound),
                    Some("master") => {}
                    Some(_) if npc => return Err(AppError::NotFound),
                    Some(_) => {}
                }
                // A sheet is created only on an immutable runtime pin; there is no pin-less create.
                if version <= 0 {
                    return Err(AppError::NotFound);
                }
                let raw = private_pin::load(&tx, version)?;
                if raw.game != campaign.game_id || raw.edition != campaign.edition_id {
                    return Err(AppError::NotFound);
                }
                let pin = Pin::Runtime {
                    version_id: version,
                    version: raw.version,
                    content_hash: raw.hash.clone(),
                    schema: 1,
                };
                let snapshot = PrivateSnapshot {
                    encoding: 1,
                    sheet_id: 0,
                    campaign_id: id,
                    game_id: campaign.game_id,
                    edition_id: campaign.edition_id,
                    custodian_id: auth.account_id(),
                    kind: "runtime".into(),
                    pin,
                    revision: 0,
                    state: "active".into(),
                    name: String::new(),
                    notes: String::new(),
                    data: serde_json::json!({}),
                };
                snapshots::authorize_edit(&tx, &auth, &snapshot)?;
                auth.recheck(&tx)?;
                tx.commit()?;
                Ok((snapshot, raw, permit))
            })
            .await?;
        let (view, permit) = tokio::task::spawn_blocking(move || {
            let immutable = Some(private_pin::validate(raw)?);
            Ok::<_, AppError>((
                SheetView {
                    snapshot,
                    npc,
                    ack: Ack::CompareAndSet,
                    seen: None,
                    immutable,
                    warning: String::new(),
                    editable: true,
                    changes: None,
                    catalogues: Vec::new(),
                    entry_links: super::catalogue::EntryLinks::new(),
                    entry_matches: super::catalogue::Matches::new(),
                    notes: super::notes::Notes::default(),
                },
                permit,
            ))
        })
        .await
        .map_err(|_| AppError::Worker)??;
        self.private_badge(admitted_auth, view, permit, true, None)
            .await
    }

    #[cfg(test)]
    pub(crate) async fn private_save(
        &self,
        auth: RequestAuth,
        view: SheetView,
        permit: OwnedSemaphorePermit,
    ) -> Result<i64, AppError> {
        self.private_save_keeping(auth, view, permit)
            .await
            .map(|(id, _)| id)
            .map_err(|(error, _)| error)
    }

    /// Saves a private sheet and hands the runtime permit back, also when the
    /// database step rejects the save, so the rejection can re-render the draft under the
    /// same permit. A worker or authorization failure returns no permit.
    pub(crate) async fn private_save_keeping(
        &self,
        auth: RequestAuth,
        mut view: SheetView,
        permit: OwnedSemaphorePermit,
    ) -> Result<(i64, OwnedSemaphorePermit), (AppError, Option<OwnedSemaphorePermit>)> {
        // The post-commit note hook is owned by the committing task (it runs after the commit
        // even when this caller is cancelled), outside the database mutex (plan §1.4, "Routes").
        let committed = self.clone();
        let request = auth.clone();
        let committed_by = auth.account_id();
        let outcome = self.run_after(move |db| crate::auth::with_domain_request(request, || {
            let result=(||{
            let tx=db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            #[cfg(test)]
            if let Some(hook)=BEFORE_SAVE_RECHECK.lock().unwrap().take(){hook(&tx)?;}
            auth.recheck(&tx)?;
            let create=view.snapshot.sheet_id==0;
            // The classification is re-read here: only a current Master creates an NPC sheet.
            if create && view.npc && role(&tx,view.snapshot.campaign_id,auth.account_id())?.as_deref()!=Some("master"){return Err(AppError::NotFound);}
            if create {snapshots::authorize_edit(&tx,&auth,&view.snapshot)?;}else{
                let old=snapshots::load(&tx,view.snapshot.sheet_id)?;
                snapshots::authorize_edit(&tx,&auth,&old)?;
                if old.revision!=view.snapshot.revision{return Err(AppError::Conflict);}
                bound_notes_hold(&tx,&old,&view)?;
            }
            if let Some(pin)=&view.immutable{
                match_pin(&view.snapshot,pin)?;pin.unchanged(&tx)?;
                if create && pin.readiness(&tx)?!=WiringStatus::Current{return Err(AppError::Invalid("Capability unavailable: wiring approval is stale, withdrawn, or evidence is unavailable."));}
            }else if create {
                return Err(AppError::Invalid("Capability unavailable: a sheet is created only on an approved runtime definition."));
            }
            if create {
                let retained:i64=tx.query_row("SELECT count(*) FROM private_sheets WHERE campaign_id=?1 AND custodian_id=?2",params![view.snapshot.campaign_id,view.snapshot.custodian_id],|r|r.get(0))?;
                if retained>=super::RETAINED_PER_CUSTODIAN{return Err(AppError::Invalid("Private sheet retained capacity reached; frozen sheets remain retained."));}
                let max:i64=tx.query_row("SELECT coalesce(max(id),0) FROM private_sheets",[],|r|r.get(0))?;
                view.snapshot.sheet_id=max.checked_add(1).ok_or(AppError::Conflict)?;
            }
            let result=snapshots::write_classified(&tx,&auth,view.snapshot,if create{"create"}else{"edit"},view.immutable.as_ref(),create&&view.npc)?;
            let seen_changed=acknowledge_own_save(&tx,&result,if create{Ack::Witnessed}else{view.ack},&auth)?;
            // Change notes join the revision in the same transaction (D-T); any failure rolls
            // the whole save back.
            #[cfg(test)]
            if let Some(hook)=super::notes::BEFORE_INSERT.lock().unwrap().take(){hook(&mut view.notes.pending)?;}
            super::notes::insert(&tx,result.sheet_id,result.revision,&view.notes.pending,view.notes.bundle)?;
            let noted:Vec<String>=view.notes.pending.iter().map(|note|note.address.clone()).collect();
            tx.commit()?;Ok((result.sheet_id,result.revision,noted,result.campaign_id,seen_changed))
            })();
            Ok((result,permit))
        }), move |(result, _)| {
            if let Ok((id, revision, noted, campaign, seen_changed)) = result {
                committed.notes_committed(*id, *revision, noted);
                // Invalidation hints, after the commit and outside the mutex: the sheet change
                // for every Master watching the campaign, the seen change for the saver only.
                committed.publish(
                    std::iter::once(Hint::Sheet { campaign: *campaign, sheet: *id, revision: *revision })
                        .chain(seen_changed.then_some(Hint::Seen { campaign: *campaign, recipient: committed_by, sheet: *id })),
                );
            }
        }).await;
        match outcome {
            Ok((Ok((id, ..)), permit)) => Ok((id, permit)),
            Ok((Err(error), permit)) => Err((error, Some(permit))),
            Err(error) => Err((error, None)),
        }
    }

    /// Whether the request may edit sheet `id` now (an interpretation poll rechecks rights,
    /// plan §1.4 "Jobs"): request auth, read rights, then edit rights; `false` for a reader
    /// who may not edit, `NotFound` for one who may not read.
    pub(crate) async fn private_editable(
        &self,
        auth: RequestAuth,
        id: i64,
    ) -> Result<bool, AppError> {
        self.run_bounded_auth(move |db| {
            let tx = db.transaction()?;
            auth.recheck(&tx)?;
            snapshots::authorize_read(&tx, &auth, id)?;
            let live = snapshots::load(&tx, id)?;
            let editable = match snapshots::authorize_edit(&tx, &auth, &live) {
                Ok(()) => true,
                Err(AppError::NotFound) => false,
                Err(error) => return Err(error),
            };
            tx.commit()?;
            Ok(editable)
        })
        .await
    }

    /// The no-op save's answer (D-U): nothing is written, but the request's rights, the
    /// sheet's active state and its revision are rechecked in a transaction, so a caller who
    /// lost edit rights gets 403 (and a stale page 409) rather than "No change".
    pub(crate) async fn private_unchanged(
        &self,
        auth: RequestAuth,
        id: i64,
        revision: i64,
    ) -> Result<(), AppError> {
        self.run_campaign(auth.clone(), move |db| {
            let tx = db.transaction()?;
            #[cfg(test)]
            if let Some(hook) = BEFORE_UNCHANGED_RECHECK.lock().unwrap().take() {
                hook(&tx)?;
            }
            auth.recheck(&tx)?;
            let live = snapshots::load(&tx, id)?;
            snapshots::authorize_edit(&tx, &auth, &live)?;
            if live.revision != revision {
                return Err(AppError::Conflict);
            }
            auth.recheck(&tx)?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    async fn private_badge(
        &self,
        auth: RequestAuth,
        mut view: SheetView,
        permit: OwnedSemaphorePermit,
        create: bool,
        history: Option<i64>,
    ) -> Result<(SheetView, OwnedSemaphorePermit), AppError> {
        // Validation happens outside the connection mutex. The final read boundary
        // rechecks its exact resource, grants and readiness together after that gap.
        let canonical = serde_json::to_string(&view.snapshot)?;
        let hash = snapshots::hash(canonical.as_bytes());
        self.run_bounded_auth(move|db|{
            let tx=db.transaction()?;auth.recheck(&tx)?;
            if create {
                let current = campaign(&tx, view.snapshot.campaign_id)?;
                if current.game_id != view.snapshot.game_id
                    || current.edition_id != view.snapshot.edition_id
                    || auth.account_id() != view.snapshot.custodian_id
                    || (view.npc && role(&tx, view.snapshot.campaign_id, auth.account_id())?.as_deref() != Some("master")) {
                    return Err(AppError::NotFound);
                }
                snapshots::authorize_edit(&tx, &auth, &view.snapshot)?;
                if view.immutable.is_none() {
                    return Err(AppError::Invalid("Capability unavailable: a sheet is created only on an approved runtime definition."));
                }
            } else {
                snapshots::authorize_read(&tx, &auth, view.snapshot.sheet_id)?;
                let current = snapshots::raw_load(&tx, view.snapshot.sheet_id, history)?;
                if !current.corresponds(&view.snapshot, &canonical, &hash)? {
                    return Err(AppError::Conflict);
                }
                view.editable = history.is_none() && match snapshots::authorize_edit(&tx, &auth, &view.snapshot) {
                    Ok(()) => true,
                    Err(AppError::NotFound) => false,
                    Err(error) => return Err(error),
                };
                // A current Master's acknowledgement of the rendered revision, in the same
                // read as the correspondence check above.
                view.seen = if history.is_none() && role(&tx, view.snapshot.campaign_id, auth.account_id())?.as_deref() == Some("master") {
                    let seen: Option<i64> = tx.query_row("SELECT seen_revision FROM master_sheet_seen WHERE master_id=?1 AND sheet_id=?2", params![auth.account_id(), view.snapshot.sheet_id], |r| r.get(0)).optional()?;
                    Some(match seen {
                        Some(seen) if seen >= view.snapshot.revision => Seen::Opened(seen),
                        _ => Seen::Offer,
                    })
                } else {
                    None
                };
            }
            // Change notes in the same read as the correspondence check: the current note of
            // each live address, or a history page's own revision notes.
            if let Some(pin)=view.immutable.as_ref().filter(|_|!create){
                if let Some(revision)=history{
                    view.notes.revision=super::notes::of_revision(&tx,view.snapshot.sheet_id,revision)?;
                }else{
                    let addresses=super::notes::addresses(pin.definition(),&view.snapshot.data);
                    view.notes.current=super::notes::current(&tx,view.snapshot.sheet_id,&addresses)?;
                    // The members of the bundles those notes belong to (step 3b): one bounded query.
                    view.notes.bundles=super::notes::bundles(&tx,view.snapshot.sheet_id,&view.notes.current)?;
                    // The latest row note of each list: a removal offers Undo (slice 1.5b).
                    let lists:Vec<&str>=pin.definition().fields.iter().filter(|field|field.control==crate::definitions::Control::List&&field.formula.is_none()).map(|field|field.id.as_str()).collect();
                    view.notes.rows=super::notes::latest_rows(&tx,view.snapshot.sheet_id,&lists)?;
                }
            }
            // Current pages only: the routes read through the sheet's current revision, so a
            // history page (another revision's pin) lists no catalogue links.
            if let Some(pin)=view.immutable.as_ref().filter(|_|!create && history.is_none()){
                view.catalogues=super::catalogue::links(&tx,pin)?;
                let linking=super::catalogue::linking(&tx,pin,&view.snapshot.data);
                view.entry_links=linking.links;
                view.entry_matches=linking.matches;
            }
            if let Some(pin)=&view.immutable{
                let status=pin.readiness(&tx)?;
                if status!=WiringStatus::Current{if !view.warning.is_empty(){view.warning.push(' ');}view.warning.push_str("Wiring approval is stale, withdrawn, or evidence is unavailable. Structural interpretation remains available independently of approval; active writes require current grants and supervision. New creation is unavailable.");if create{view.editable=false;}}
            }
            auth.recheck(&tx)?;tx.commit()?;Ok((view,permit))
        }).await
    }
}

/// A saving Master's acknowledgement of the revision just written (owner decision 6): after
/// `snapshots::write`, in the save's transaction, only for a current Master (the same status
/// the `master_sheet_seen` triggers demand, so a disagreement rolls the save back). A
/// creation passes `Witnessed` (revision 1); see [`Ack`] for the others. Departure freezes never call
/// this.
fn acknowledge_own_save(
    tx: &rusqlite::Connection,
    written: &PrivateSnapshot,
    ack: Ack,
    auth: &RequestAuth,
) -> Result<bool, AppError> {
    if role(tx, written.campaign_id, auth.account_id())?.as_deref() != Some("master") {
        return Ok(false);
    }
    let (master, sheet, new) = (auth.account_id(), written.sheet_id, written.revision);
    // The mark's row count says whether it actually changed (the hint is published only then).
    let changed = match ack {
        Ack::Witnessed => raise_seen(tx, master, sheet, new)?,
        Ack::CompareAndSet => {
            tx.execute("UPDATE master_sheet_seen SET seen_revision=?3 WHERE master_id=?1 AND sheet_id=?2 AND seen_revision=?3-1", params![master, sheet, new])?
        }
    };
    Ok(changed == 1)
}

/// Raises Master `master`'s mark of `sheet` to `revision`; the mark never lowers. Returns the
/// number of changed rows: 0 when the mark already reached `revision`.
fn raise_seen(
    tx: &rusqlite::Connection,
    master: i64,
    sheet: i64,
    revision: i64,
) -> Result<usize, AppError> {
    Ok(tx.execute("INSERT INTO master_sheet_seen(master_id,sheet_id,seen_revision) VALUES(?1,?2,?3) ON CONFLICT(master_id,sheet_id) DO UPDATE SET seen_revision=excluded.seen_revision WHERE excluded.seen_revision>seen_revision", params![master, sheet, revision])?)
}

impl Store {
    /// Records that the requesting current Master has opened revision `revision` of sheet
    /// `id` (the click-only `POST /private-sheets/{id}/seen`). The revision must exist in the
    /// sheet's history; the stored mark only ever rises (`max(old, submitted)`), so a stale
    /// open never lowers it and a concurrent newer revision stays "Changed". No sheet revision
    /// or history is written.
    pub(crate) async fn acknowledge_seen(
        &self,
        auth: RequestAuth,
        id: i64,
        revision: i64,
    ) -> Result<(), AppError> {
        self.run_publishing(auth.clone(), move |db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            auth.recheck(&tx)?;
            let campaign: i64 = tx
                .query_row("SELECT campaign_id FROM private_sheets WHERE id=?1", [id], |r| r.get(0))
                .optional()?
                .ok_or(AppError::NotFound)?;
            if role(&tx, campaign, auth.account_id())?.as_deref() != Some("master") {
                return Err(AppError::NotFound);
            }
            let exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM private_sheet_history WHERE sheet_id=?1 AND revision=?2)",
                params![id, revision],
                |r| r.get(0),
            )?;
            if !exists {
                return Err(AppError::Invalid("That revision does not exist."));
            }
            let changed = raise_seen(&tx, auth.account_id(), id, revision)? == 1;
            auth.recheck(&tx)?;
            tx.commit()?;
            let hints = changed
                .then_some(Hint::Seen { campaign, recipient: auth.account_id(), sheet: id })
                .into_iter()
                .collect();
            Ok(((), hints))
        })
        .await
    }
}
