//! `GET /api/list/watch`: a resource list kept live by the watch API, as
//! server-sent events. The server lists, watches from the list's version and
//! keeps the rows; `table` sends the whole list as `/api/list` would (after a
//! change at most once a second, and every 5 seconds for AGE and CPU/MEM),
//! `poll` tells the page to poll instead (it cannot be watched), `failed` ends it.

use std::{convert::Infallible, time::Duration};

use axum::{
    extract::{Query, State},
    response::sse::{Event, KeepAlive, Sse},
};
use futures::Stream;
use tokio::{sync::mpsc, task::JoinSet};

use super::{AbortOnDrop, ApiError, S, Srv, bad, list_json};
use crate::{
    k8s::{Kube, ListQuery},
    watch::{self as live, Change, End, Shape, Target},
};

pub(super) async fn list(
    State(srv): S,
    Query(t): Query<super::Target>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiError> {
    let (kube, q) = {
        let c = srv.current().await;
        (c.kube.clone(), t.list_query(&c.resources)?)
    };
    if !live::watchable(&q.resource) {
        return Err(bad(format!("{} cannot be watched", q.resource.plural)));
    }
    let (tx, rx) = mpsc::unbounded_channel::<Event>();
    let mut stop = srv.shutdown.subscribe();
    let task = tokio::spawn(async move {
        let end = tokio::select! {
            e = run(&srv, &kube, &q, &tx) => e,
            _ = stop.changed() => Event::default().event("failed").data("the web UI stopped"),
        };
        let _ = tx.send(end);
    });
    let guard = AbortOnDrop(task.abort_handle());
    let stream = futures::stream::unfold((rx, guard), |(mut rx, guard)| async move {
        rx.recv().await.map(|ev| (Ok(ev), (rx, guard)))
    });
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

/// What a watch task reports.
enum Ev {
    Rows(Option<String>, Vec<Change>),
    End(End),
}

/// List and watch until the page goes away (a send fails) or watching is
/// not possible; returns the last event to send.
async fn run(srv: &Srv, kube: &Kube, q: &ListQuery, tx: &mpsc::UnboundedSender<Event>) -> Event {
    let set = q.namespace.as_deref().is_none_or(|n| n.contains(','));
    let shape = Shape { ns_column: q.resource.namespaced && set };
    let mut fails = 0u32;
    loop {
        if srv.settings.config().watch == Some(false) {
            return Event::default().event("poll").data("watch: false in the config file");
        }
        let (mut base, versions, failed) = match kube.list_table_versions(q).await {
            Ok(x) => x,
            Err(e) => return Event::default().event("failed").data(format!("{e:#}")),
        };
        if !send_table(srv, kube, q, &base, &failed, tx).await {
            return Event::default();
        }
        let (etx, mut erx) = mpsc::unbounded_channel::<Ev>();
        // Dropped at the end of this round: its watches stop with it.
        let mut watches = JoinSet::new();
        for target in Target::for_list(q, versions) {
            let (kube, etx, shape, columns) = (kube.clone(), etx.clone(), shape.clone(), base.columns.clone());
            watches.spawn(async move {
                let send = |c: Vec<Change>| etx.send(Ev::Rows(None, c)).is_ok();
                let end = live::run(&kube, &target, &columns, &shape, send).await;
                let _ = etx.send(Ev::End(end));
            });
        }
        drop(etx);
        let started = tokio::time::Instant::now();
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        let (mut dirty, mut sent) = (false, tokio::time::Instant::now());
        // Why this round ended: `None` lists again at once.
        let wait = loop {
            tokio::select! {
                ev = erx.recv() => match ev {
                    // Rows do not reset the failures: a stream cut a few seconds
                    // in delivers some, and would be retried every second for good.
                    Some(Ev::Rows(kind, changes)) => {
                        if !live::apply(&mut base, changes, kind.as_deref()) {
                            break None;
                        }
                        dirty = true;
                    }
                    Some(Ev::End(End::Closed | End::Gone)) | None => {
                        fails = 0;
                        break None;
                    }
                    Some(Ev::End(End::Unsupported(why))) => return Event::default().event("poll").data(why),
                    Some(Ev::End(End::Failed(why))) => {
                        // A round that watched a good while was working: count again.
                        if started.elapsed() >= live::HEALTHY {
                            fails = 0;
                        }
                        fails += 1;
                        if fails >= 3 {
                            return Event::default().event("poll").data(why);
                        }
                        break Some(Duration::from_secs(1 << (fails - 1)));
                    }
                },
                _ = tick.tick() => {
                    if started.elapsed() >= Duration::from_secs(300) {
                        break None;
                    }
                    if dirty || sent.elapsed() >= Duration::from_secs(5) {
                        live::refresh_ages(&mut base);
                        if !send_table(srv, kube, q, &base, &failed, tx).await {
                            return Event::default();
                        }
                        (dirty, sent) = (false, tokio::time::Instant::now());
                    }
                }
            }
        };
        drop(watches);
        if let Some(d) = wait {
            if tx.send(Event::default().event("reconnecting").data("")).is_err() {
                return Event::default();
            }
            tokio::time::sleep(d).await;
        }
    }
}

/// Send the rows as `/api/list` gives them; false when the page has gone.
async fn send_table(
    srv: &Srv,
    kube: &Kube,
    q: &ListQuery,
    base: &crate::k8s::TableData,
    failed: &[String],
    tx: &mpsc::UnboundedSender<Event>,
) -> bool {
    let (out, _) = list_json(srv, kube, q, base.clone(), failed.to_vec()).await;
    tx.send(Event::default().event("table").data(out.to_string())).is_ok()
}
