use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use trailbase_schema::db::QualifiedName;

use crate::auth::User;
use crate::records::filter::Filter;
use crate::records::subscribe::event::{EventCandidate, EventPayload};
use crate::records::subscribe::hook::HookHandle;

/// Composite id uniquely identifying a subscription within the context of a specific connection
/// (i.e. there's no connection id).
///
/// If row_id is Some, this is considered to reference a subscription to a specific record.
#[derive(Clone, Debug)]
pub struct SubscriptionId {
  pub table_name: QualifiedName,
  sub_id: i64,
  row_id: Option<i64>,
}

impl SubscriptionId {
  #[inline]
  pub fn new(table_name: &QualifiedName, row_id: Option<i64>) -> SubscriptionId {
    static SUBSCRIPTION_COUNTER: AtomicI64 = AtomicI64::new(0);

    return SubscriptionId {
      table_name: table_name.clone(),
      sub_id: SUBSCRIPTION_COUNTER.fetch_add(1, Ordering::SeqCst),
      row_id,
    };
  }
}

/// Represents a singular subscription.
pub struct Subscription {
  /// Id uniquely identifying this subscription.
  pub id: SubscriptionId,
  /// Name of the API this subscription is subscribed to. We need to lookup the Record API on the
  /// hot path to make sure we're getting the latest configuration.
  pub record_api_name: String,
  /// User associated with subscriber.
  pub user: Option<User>,
  /// Record filter.
  pub filter: Filter,
  /// Channel for sending events to the SSE handler.
  pub sender: async_channel::Sender<EventCandidate>,

  /// Tracks candidate events to detect loss (e.g. non-blocking `.try_send()` fail on full channel).
  pub candidate_seq: AtomicI64,

  /// Keeps the SQLite connection hooks alive.
  pub _handle: HookHandle,
}

#[derive(Default)]
pub struct Subscriptions {
  /// A list of table subscriptions for this table.
  table: Vec<Arc<Subscription>>,

  /// A map of record subscriptions for this.
  record: HashMap<i64, Vec<Arc<Subscription>>>,
}

impl Subscriptions {
  pub fn is_empty(&self) -> bool {
    return self.table.is_empty() && self.record.is_empty();
  }

  pub fn remove(&mut self, id: &SubscriptionId) {
    if let Some(row_id) = id.row_id {
      let Some(entries) = self.record.get_mut(&row_id) else {
        return;
      };

      entries.retain(|s| s.id.sub_id != id.sub_id);
      if entries.is_empty() {
        self.record.remove(&row_id);
      }
    } else {
      self.table.retain(|s| s.id.sub_id != id.sub_id);
    }
  }

  pub fn add(&mut self, subscription: Arc<Subscription>) {
    if let Some(row_id) = subscription.id.row_id {
      self.record.entry(row_id).or_default().push(subscription);
    } else {
      self.table.push(subscription);
    }
  }

  #[inline]
  pub fn matching_subscription(&self, row_id: i64) -> bool {
    return !self.table.is_empty() || self.record.contains_key(&row_id);
  }

  /// broker the event to all matching subscriptions (record & table).
  ///
  /// NOTE: If/when latency becomes an issue we could do all the brokering (both records & tables as
  /// well as across subscriptions) in parallel, however it's already a non-blocking buffered send.
  pub fn broker(
    &mut self,
    row_id: i64,
    record_and_event: Arc<EventPayload>,
    buffer: &mut Vec<usize>,
  ) {
    // First broker record subscriptions.j
    if let Some(record_subscriptions) = self.record.get_mut(&row_id) {
      debug_assert!(
        !record_subscriptions.is_empty(),
        "should have been cleaned up by remove()"
      );

      buffer.clear();
      broker_subscriptions(record_subscriptions, &record_and_event, buffer);

      for idx in buffer.iter().rev() {
        record_subscriptions.remove(*idx);
      }
    }

    // Then broker table subscriptions.
    if !self.table.is_empty() {
      buffer.clear();
      broker_subscriptions(&self.table, &record_and_event, buffer);

      for idx in buffer.iter().rev() {
        self.table.remove(*idx);
      }
    }
  }

  pub fn shutdown(&mut self) {
    for sub in std::mem::take(&mut self.table) {
      sub.sender.close();
    }

    for (_id, subs) in std::mem::take(&mut self.record) {
      for sub in subs {
        sub.sender.close();
      }
    }
  }

  #[cfg(test)]
  pub fn num_record_subscriptions(&self) -> usize {
    let mut count: usize = 0;
    for record in self.record.values() {
      count += record.len();
    }
    return count;
  }

  #[cfg(test)]
  pub fn num_table_subscriptions(&self) -> usize {
    return self.table.len();
  }
}

#[inline]
fn broker_subscriptions(
  subs: &[Arc<Subscription>],
  payload: &Arc<EventPayload>,
  dead_subscriptions: &mut Vec<usize>,
) {
  for (idx, sub) in subs.iter().enumerate() {
    // Cloning the event. It's important that we use a try_send here to not block other
    // subscriptions if a subscriber is slow and their channel fills up.
    if let Err(err) = sub.sender.try_send(EventCandidate {
      payload: payload.clone(),
      seq: sub.candidate_seq.fetch_add(1, Ordering::SeqCst),
    }) {
      match err {
        async_channel::TrySendError::Full(ev) => {
          log::debug!("Channel full, dropping event: {ev:?}");
        }
        async_channel::TrySendError::Closed(_ev) => {
          dead_subscriptions.push(idx);
        }
      }
    };
  }
}
