use parking_lot::RwLock;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use trailbase_qs::ValueOrComposite;
use trailbase_reactive::AsyncReactive;

use crate::aes::KeyType;
use crate::auth::{Tenant, User};
use crate::records::RecordError;
use crate::records::subscribe::event::{EventCandidate, EventPayload};
use crate::records::subscribe::state::{AutoCleanupEventStream, PerConnectionState, RecordApis};
use crate::records::subscribe::subscription::Subscription;
use crate::records::{RecordApi, RecordApiByName};

pub struct SubscriptionManager {
  /// Record API configurations.
  record_apis: AsyncReactive<HashSet<RecordApiByName>>,

  /// Manages subscriptions for different connections based on `conn.id()`.
  ///
  /// TODO: The lifecycle is pretty complex right now. The manager keeps the state alive, while the
  /// actual subscriptions keep the connection hook alive. We also have the
  /// PerConnectionStateInternal::remove_subscriptions` remove entries from this list but it's
  /// inherently racy. We may be better off holding only `Weak` references here and occasionally
  /// cleaning up dead references or using some sort of intrinsic linked list (would need to be
  /// thread-safe).
  connections: Arc<RwLock<Vec<(i64, PerConnectionState)>>>,

  /// Key for encrypting opaque file tokens.
  file_token_key: KeyType,
}

impl SubscriptionManager {
  pub fn new(
    file_token_key: &KeyType,
    record_apis: AsyncReactive<HashSet<RecordApiByName>>,
  ) -> Self {
    let connections = Arc::new(RwLock::new(Vec::<(i64, PerConnectionState)>::new()));

    // Hot-reload observer: when the RecordApis change we have to update the PerConnectionState w/o
    // dropping the connections to keep subscriptions alive.
    record_apis.add_observer({
      let weak = Arc::downgrade(&connections);

      move |record_apis| {
        let Some(connections) = weak.upgrade() else {
          return;
        };

        for per_conn_state in connections.read().iter() {
          per_conn_state.1.hot_reload(record_apis)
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

    for per_conn_state in std::mem::take(&mut *connections) {
      per_conn_state.1.shutdown();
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
      .await?;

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
      .await?;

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
  ) -> Result<PerConnectionState, RecordError> {
    let mut lock = self.connections.upgradable_read();
    for per_conn_state in lock.iter() {
      if per_conn_state.1.matches_record_api(api.api_name(), tenant) {
        debug_assert!(per_conn_state.1.is_alive());

        return Ok(per_conn_state.1.clone());
      }
    }

    let seq: i64 = STATE_COUNTER.fetch_add(1, Ordering::SeqCst);
    let self_remove = Box::new({
      let weak_connections = Arc::downgrade(&self.connections);

      move || {
        if let Some(connections) = weak_connections.upgrade() {
          // We only remove it if there's no other reference to the connection state floating
          // around, e.g. via a concurrent `get_per_connection_state`.
          if Arc::strong_count(&connections) <= 2 {
            connections.write().retain(|entry| entry.0 != seq);
          }
        }
      }
    });

    let record_apis = self.record_apis.ptr().await;
    let conn = api.conn(tenant).await?;

    return Ok(lock.with_upgraded(|m| {
      let state = if let Some(tenant) = tenant {
        PerConnectionState::new(
          &self.file_token_key,
          conn.clone(),
          api.connection_metadata().clone(),
          RecordApis::PerTenant {
            tenant: tenant.clone(),
            api: api.clone(),
          },
          self_remove,
        )
      } else {
        PerConnectionState::new(
          &self.file_token_key,
          conn.clone(),
          api.connection_metadata().clone(),
          RecordApis::Shared(filter_record_apis_by_shared_connection(&conn, &record_apis)),
          self_remove,
        )
      };

      m.push((seq, state.clone()));

      return state;
    }));
  }

  #[cfg(test)]
  pub fn num_record_subscriptions(&self) -> usize {
    let mut count: usize = 0;
    for state in self.connections.read().iter() {
      count += state.1.num_record_subscriptions();
    }
    return count;
  }

  #[cfg(test)]
  pub fn num_table_subscriptions(&self) -> usize {
    let mut count: usize = 0;
    for state in self.connections.read().iter() {
      count += state.1.num_table_subscriptions();
    }
    return count;
  }

  #[cfg(test)]
  pub fn num_connection_entries(&self) -> usize {
    return self.connections.read().len();
  }
}

/// Filters out all the APIs that could be serve by the given `conn`.
fn filter_record_apis_by_shared_connection(
  conn: &trailbase_sqlite::Connection,
  record_apis: &HashSet<RecordApiByName>,
) -> HashSet<RecordApiByName> {
  return record_apis
    .iter()
    .flat_map(|api| {
      if !api.enable_subscriptions() {
        return None;
      }

      if api.is_multi_tenant() {
        return None;
      }

      return if api.single_tenant_conn().id() == conn.id() {
        Some(RecordApiByName(api.0.clone()))
      } else {
        None
      };
    })
    .collect();
}

static STATE_COUNTER: AtomicI64 = AtomicI64::new(0);
