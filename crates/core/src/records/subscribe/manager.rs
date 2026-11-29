use parking_lot::RwLock;
use std::collections::HashSet;
use std::sync::Arc;
use trailbase_qs::ValueOrComposite;
use trailbase_reactive::AsyncReactive;

use crate::aes::KeyType;
use crate::auth::{Tenant, User};
use crate::records::RecordError;
use crate::records::subscribe::event::EventCandidate;
use crate::records::subscribe::state::{AutoCleanupEventStream, PerConnectionState, RecordApis};
use crate::records::subscribe::subscription::Subscription;
use crate::records::{RecordApi, RecordApiByName};

pub struct SubscriptionManager {
  /// Record API configurations.
  record_apis: AsyncReactive<HashSet<RecordApiByName>>,

  /// Manages subscriptions for different connections based on `conn.id()`.
  connections: Arc<RwLock<Vec<(usize, PerConnectionState)>>>,

  /// Key for encrypting opaque file tokens.
  file_token_key: KeyType,
}

impl SubscriptionManager {
  pub fn new(
    file_token_key: &KeyType,
    record_apis: AsyncReactive<HashSet<RecordApiByName>>,
  ) -> Self {
    let connections = Arc::new(RwLock::new(Vec::<(usize, PerConnectionState)>::new()));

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
    let connections = {
      let mut lock = cfg_select! {
        test => self.connections.try_write_for(std::time::Duration::from_millis(500)).expect("Failed to acquire cleanup lock: skipping"),
        _ => self.connections.write(),
      };

      std::mem::take(&mut *lock)
    };

    for per_conn_state in connections {
      per_conn_state.1.shutdown();
    }
  }

  pub async fn add_table_subscription(
    &self,
    api: RecordApi,
    user: Option<User>,
    filter: Option<ValueOrComposite>,
  ) -> Result<(AutoCleanupEventStream, Arc<Subscription>), RecordError> {
    let (sender, receiver) = async_channel::bounded::<EventCandidate>(64);

    let mut lock = self.connections.upgradable_read();
    let state = self
      .get_per_connection_state(
        &mut lock,
        &api,
        user.as_ref().and_then(|u| u.tenant.as_ref()),
      )
      .await?;

    let subscription = state
      .add_table_subscription(api, user, filter, sender)
      .await?;

    let receiver = AutoCleanupEventStream::new(receiver, &state, subscription.id.clone());

    // IMPORTANT: We're holding the lock until the subscription has been added to avoid racing
    // connection clean-up.
    drop(lock);

    return Ok((receiver, subscription));
  }

  pub async fn add_record_subscription(
    &self,
    api: RecordApi,
    record: trailbase_sqlite::Value,
    user: Option<User>,
  ) -> Result<(AutoCleanupEventStream, Arc<Subscription>), RecordError> {
    let (sender, receiver) = async_channel::bounded::<EventCandidate>(64);

    let mut lock = self.connections.upgradable_read();
    let state = self
      .get_per_connection_state(
        &mut lock,
        &api,
        user.as_ref().and_then(|u| u.tenant.as_ref()),
      )
      .await?;

    let subscription = state
      .add_record_subscription(api, record, user, sender.clone())
      .await?;

    let receiver = AutoCleanupEventStream::new(receiver, state, subscription.id.clone());

    // IMPORTANT: We're holding the lock until the subscription has been added to avoid racing
    // connection clean-up.
    drop(lock);

    return Ok((receiver, subscription));
  }

  async fn get_per_connection_state<'a>(
    &self,
    lock: &'a mut parking_lot::RwLockUpgradableReadGuard<'_, Vec<(usize, PerConnectionState)>>,
    api: &RecordApi,
    tenant: Option<&Tenant>,
  ) -> Result<&'a PerConnectionState, RecordError> {
    if let Some(pos) = lock
      .iter()
      .position(|(_, s)| s.matches_record_api(api.api_name(), tenant))
    {
      return Ok(&lock.get(pos).expect("read locked").1);
    }

    let record_apis = self.record_apis.snapshot();
    let conn = api.conn(tenant).await?;
    let conn_id = conn.id();

    debug_assert!(
      lock.iter().find(|e| e.0 == conn_id).is_none(),
      "should have been found by match above"
    );

    let maybe_cleanup_connection = Box::new({
      let weak_connections = Arc::downgrade(&self.connections);

      move || {
        // Needs to be a task because PerConnectionState::is_empty_blocking() is blocking.
        tokio::spawn({
          let weak_connections = weak_connections.clone();

          async move {
            if let Some(connections) = weak_connections.upgrade() {
              let mut lock = cfg_select! {
                test => connections.try_write_for(std::time::Duration::from_millis(500)).expect("Failed to acquire cleanup lock"),
                _ => connections.write(),
              };

              lock.retain(|entry| {
                if entry.0 != conn_id {
                  return true;
                }

                // We need to check here before removing, because a new subscription may have been
                // added concurrently since we got here.
                return !entry.1.is_empty_blocking();
              });
            }
          }
        });
      }
    });

    lock.with_upgraded(|m| {
      let state = if let Some(tenant) = tenant {
        PerConnectionState::new(
          &self.file_token_key,
          conn.clone(),
          api.connection_metadata().clone(),
          RecordApis::PerTenant {
            tenant: tenant.clone(),
            api: api.clone(),
          },
          maybe_cleanup_connection,
        )
      } else {
        PerConnectionState::new(
          &self.file_token_key,
          conn.clone(),
          api.connection_metadata().clone(),
          RecordApis::Shared(filter_record_apis_by_shared_connection(&conn, &record_apis)),
          maybe_cleanup_connection,
        )
      };

      m.push((conn_id, state));
    });

    return Ok(&lock.last().expect("just pushed").1);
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
