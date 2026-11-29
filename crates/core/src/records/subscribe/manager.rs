use parking_lot::RwLock;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use trailbase_qs::ValueOrComposite;
use trailbase_reactive::AsyncReactive;

use crate::aes::KeyType;
use crate::auth::{Tenant, User};
use crate::records::RecordError;
use crate::records::subscribe::event::EventPayload;
use crate::records::subscribe::state::{
  AutoCleanupEventStream, EventCandidate, PerConnectionState, Subscription,
};
use crate::records::{RecordApi, RecordApiByName};

pub struct SubscriptionManager {
  /// Record API configurations.
  record_apis: AsyncReactive<HashSet<RecordApiByName>>,

  /// Manages subscriptions for different connections based on `conn.id()`.
  ///
  /// FIXME: This should probably be keyed by (tenant, api).
  connections: Arc<RwLock<HashMap</* conn id= */ usize, PerConnectionState>>>,

  /// Key for encrypting opaque file tokens.
  file_token_key: KeyType,
}

impl SubscriptionManager {
  pub fn new(
    file_token_key: &KeyType,
    record_apis: AsyncReactive<HashSet<RecordApiByName>>,
  ) -> Self {
    let connections = Arc::new(RwLock::new(HashMap::new()));

    record_apis.add_observer({
      let weak = Arc::downgrade(&connections);

      move |record_apis| {
        let Some(connections) = weak.upgrade() else {
          return;
        };

        let mut lock = connections.write();

        let mut old: HashMap<usize, PerConnectionState> = std::mem::take(&mut lock);
        for api in record_apis.iter() {
          if !api.enable_subscriptions() {
            continue;
          }

          // FIXME: Needs to be pushed into an async task to get per-tenant conn.
          let conn_id = api.single_tenant_conn().id();

          // TODO: Skip/cleanup subscriptions from existing entries for tables that not longer have
          // a corresponding API.
          if let Some(existing) = old.remove(&conn_id) {
            let apis = filter_record_apis(conn_id, record_apis);
            let Some(first) = apis.iter().nth(0) else {
              continue;
            };

            // Update metadata and add back.
            existing.update(first.connection_metadata().clone(), apis);
            lock.insert(conn_id, existing);
          }
        }
      }
    });

    return Self {
      record_apis,
      connections,
      file_token_key: *file_token_key,
    };
  }

  pub fn shutdown(&self) {
    let mut connections = self.connections.write();
    for (db, conn) in connections.drain() {
      log::debug!("SubscriptionManager::shutdown (conn id = {db})");
      conn.shutdown();
    }
  }

  pub async fn add_sse_table_subscription(
    &self,
    api: RecordApi,
    user: Option<User>,
    filter: Option<ValueOrComposite>,
  ) -> Result<(AutoCleanupEventStream, Arc<Subscription>), RecordError> {
    let (sender, receiver) = async_channel::bounded::<EventCandidate>(64);
    let state = self
      .get_per_connection_state(&api, user.as_ref().and_then(|u| u.tenant.as_ref()))
      .await;

    let subscription = state
      .add_table_subscription(api, user, filter, sender.clone())
      .await?;

    // Send an immediate comment to flush SSE headers and establish the connection
    if sender
      .send(EventCandidate {
        payload: Arc::new(EventPayload::ping()),
        seq: subscription.candidate_seq.fetch_add(1, Ordering::SeqCst),
      })
      .await
      .is_err()
    {
      return Err(RecordError::BadRequest("channel already closed"));
    }

    return Ok((
      AutoCleanupEventStream::new(receiver, &state, subscription.id.clone()),
      subscription,
    ));
  }

  pub async fn add_sse_record_subscription(
    &self,
    api: RecordApi,
    record: trailbase_sqlite::Value,
    user: Option<User>,
  ) -> Result<(AutoCleanupEventStream, Arc<Subscription>), RecordError> {
    let (sender, receiver) = async_channel::bounded::<EventCandidate>(64);
    let state = self
      .get_per_connection_state(&api, user.as_ref().and_then(|u| u.tenant.as_ref()))
      .await;

    let subscription = state
      .clone()
      .add_record_subscription(api, record, user, sender.clone())
      .await?;

    // Send an immediate comment to flush SSE headers and establish the connection
    if sender
      .send(EventCandidate {
        payload: Arc::new(EventPayload::ping()),
        seq: subscription.candidate_seq.fetch_add(1, Ordering::SeqCst),
      })
      .await
      .is_err()
    {
      return Err(RecordError::BadRequest("channel already closed"));
    }

    return Ok((
      AutoCleanupEventStream::new(receiver, &state, subscription.id.clone()),
      subscription,
    ));
  }

  pub async fn get_per_connection_state(
    &self,
    api: &RecordApi,
    tenant: Option<&Tenant>,
  ) -> PerConnectionState {
    // QUESTION: Can we support subscriptions for tenant DBs?
    debug_assert!(!api.is_multi_tenant());

    let conn = api.conn(tenant).await.expect("FIXME");
    let conn_id: usize = conn.id();

    let mut lock = self.connections.upgradable_read();
    if let Some(state) = lock.get(&conn_id) {
      return state.clone();
    }

    let record_apis = self.record_apis.ptr().await;

    return lock.with_upgraded(|m| {
      return match m.entry(conn_id) {
        Entry::Occupied(v) => v.get().clone(),
        Entry::Vacant(v) => {
          let state = PerConnectionState::new(
            &self.file_token_key,
            conn.clone(),
            api.connection_metadata().clone(),
            filter_record_apis(conn_id, &record_apis),
            tenant.cloned(),
          );

          v.insert(state).clone()
        }
      };
    });
  }

  #[cfg(test)]
  pub fn num_record_subscriptions(&self) -> usize {
    let mut count: usize = 0;
    for state in self.connections.read().values() {
      count += state.num_record_subscriptions();
    }
    return count;
  }

  #[cfg(test)]
  pub fn num_table_subscriptions(&self) -> usize {
    let mut count: usize = 0;
    for state in self.connections.read().values() {
      count += state.num_table_subscriptions();
    }
    return count;
  }
}

fn filter_record_apis(
  conn_id: usize,
  record_apis: &HashSet<RecordApiByName>,
) -> HashSet<RecordApiByName> {
  return record_apis
    .iter()
    .flat_map(|api| {
      if !api.enable_subscriptions() {
        return None;
      }

      return if api.single_tenant_conn().id() == conn_id {
        Some(RecordApiByName(api.0.clone()))
      } else {
        None
      };
    })
    .collect();
}
