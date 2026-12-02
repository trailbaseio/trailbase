use async_channel::WeakReceiver;
use futures_util::Stream;
use log::*;
use parking_lot::RwLock;
use pin_project_lite::pin_project;
use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::sync::atomic::AtomicI64;
use std::sync::{Arc, Weak};
use std::task::{Context, Poll};
use std::time::Duration;
use trailbase_qs::ValueOrComposite;
use trailbase_schema::db::metadata::has_file_columns;
use trailbase_schema::db::{QualifiedName, QualifiedNameEscaped};
use trailbase_schema::json::{FileMetadataSanitizer, record_to_json_expand};

use crate::aes::KeyType;
use crate::auth::{Tenant, User};
use crate::records::file_token::build_file_metadata_sanitizer;
use crate::records::filter::{Filter, qs_filter_to_record_filter};
use crate::records::subscribe::event::{EventCandidate, EventError, EventPayload, Record};
use crate::records::subscribe::hook::{BrokerEvent, CommittedEvent, RecordAction, WeakHookHandle};
use crate::records::subscribe::subscription::{Subscription, SubscriptionId, Subscriptions};
use crate::records::{RecordApi, RecordApiByName, RecordError};
use crate::schema_metadata::ConnectionMetadata;

/// RAII type for automatically cleaning up subscriptions when the receiving side gets dropped,
/// e.g. client disconnects.
struct AutoCleanupEventStreamState {
  receiver: WeakReceiver<EventCandidate>,
  state: Weak<RwLock<PerConnectionStateInternal>>,
  id: SubscriptionId,
}

impl Drop for AutoCleanupEventStreamState {
  fn drop(&mut self) {
    // Subscriptions can be cleaned up either by the sender, i.e. when trying to broker events and
    // tables or records get deleted, or by the client-receiver, e.g. by disconnecting.
    // When dropped by the client-side, we need to clean up the subscription.
    if self.receiver.upgrade().is_some() {
      if let Some(state) = self.state.upgrade() {
        let Some(mut lock) = state.try_write_for(Duration::from_millis(500)) else {
          error!("Failed to acquire auto-cleanup lock: skipping");
          return;
        };

        lock.remove_subscription(&self.id);
      }
    } else {
      debug!("Subscription cleaned up already by the sender side.");
    }
  }
}

pin_project! {
  /// Receiver wrapper that knows how to cleanup the corresponding subscription.
  #[must_use = "streams do nothing unless polled"]
  pub struct AutoCleanupEventStream {
    state: AutoCleanupEventStreamState,

    #[pin]
    pub receiver: async_channel::Receiver<EventCandidate>,
  }
}
impl AutoCleanupEventStream {
  pub fn new(
    receiver: async_channel::Receiver<EventCandidate>,
    state: &PerConnectionState,
    id: SubscriptionId,
  ) -> Self {
    return Self {
      state: AutoCleanupEventStreamState {
        receiver: receiver.downgrade(),
        state: Arc::downgrade(&state.state),
        id,
      },
      receiver,
    };
  }
}

impl Stream for AutoCleanupEventStream {
  type Item = EventCandidate;

  fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
    let mut this = self.project();
    let res = futures_util::ready!(this.receiver.as_mut().poll_next(cx));
    Poll::Ready(res)
  }

  fn size_hint(&self) -> (usize, Option<usize>) {
    self.receiver.size_hint()
  }
}

pub enum RecordApis {
  Shared(HashSet<RecordApiByName>),
  PerTenant {
    /// The actual tenant, if this state represents a multi-tenant connection.
    tenant: Tenant,
    api: RecordApi,
  },
}

pub(super) struct PerConnectionStateInternal {
  /// Denormalized metadata. We could also grab this from:
  ///   `record_apis.read().nth(0).unwrap().connection_metadata()`.
  connection_metadata: Arc<ConnectionMetadata>,

  /// Metadata: always updated together when config -> record APIs change.
  record_apis: RecordApis,

  /// Map from table name to row id to list of subscriptions.
  ///
  /// NOTE: Use layered locking to allow cleaning up per-table subscriptions w/o having to
  /// exclusively lock the entire map.
  subscriptions: HashMap</* table_name= */ QualifiedName, Subscriptions>,

  /// Key for encrypting opaque file tokens.
  file_token_key: KeyType,

  /// Removes `PreConnectionState` from `SubscriptionManager`.
  maybe_cleanup_connection: Box<dyn Fn() + Send + Sync>,

  /// Just a dead-subscriptions buffer to reduce allocations.
  buffer: Vec<usize>,
}

impl PerConnectionStateInternal {
  fn remove_subscription(&mut self, id: &SubscriptionId) {
    let Some(subscriptions_on_table) = self.subscriptions.get_mut(&id.table_name) else {
      return;
    };

    subscriptions_on_table.remove(id);

    if subscriptions_on_table.is_empty() {
      self.subscriptions.remove(&id.table_name);
    }

    if self.subscriptions.is_empty() {
      (self.maybe_cleanup_connection)();
    }
  }

  fn remove_all_subscriptions(&mut self) {
    self.subscriptions.clear();
    (self.maybe_cleanup_connection)();
  }
}

pub struct PerConnectionState {
  /// The state associated with this connection: subscriptions, metadata, ... .
  state: Arc<RwLock<PerConnectionStateInternal>>,
  /// Manages the installed hooks for the associated connection. Kept alive by subscriptions above.
  /// Separate from state above, because the state is also passed into the hook-handler here.
  weak_hook_handle: Arc<WeakHookHandle>,
}

impl PerConnectionState {
  pub fn new(
    file_token_key: &KeyType,
    conn: trailbase_sqlite::Connection,
    connection_metadata: Arc<ConnectionMetadata>,
    record_apis: RecordApis,
    maybe_cleanup_connection: Box<dyn Fn() + Send + Sync>,
  ) -> Self {
    let state = Arc::new(RwLock::new(PerConnectionStateInternal {
      connection_metadata,
      record_apis,
      subscriptions: Default::default(),
      file_token_key: *file_token_key,
      maybe_cleanup_connection,
      buffer: Default::default(),
    }));

    let weak_hook_handle = Arc::new(WeakHookHandle::new(
      conn,
      {
        let state = state.clone();

        move |event| {
          let mut lock = state.write();
          match event {
            BrokerEvent::EventLoss => {
              lock.remove_all_subscriptions();
            }
            BrokerEvent::Event(event) => {
              broker(&mut lock, event);
            }
          };
        }
      },
      /*uninstall=*/ None,
    ));

    return Self {
      state,
      weak_hook_handle,
    };
  }

  pub fn hot_reload(&self, record_apis: &HashSet<RecordApiByName>) {
    let Some(mut lock) = self.state.try_write_for(Duration::from_millis(500)) else {
      error!("Failed to acquire hot-reload lock: skipping");
      return;
    };
    let mut new_connection_metadata: Option<Arc<ConnectionMetadata>> = None;

    match &mut lock.record_apis {
      RecordApis::PerTenant { api, .. } => {
        for candidate in record_apis {
          if api.api_name() == candidate.api_name() {
            new_connection_metadata = Some(candidate.connection_metadata().clone());
            *api = candidate.0.clone();
            break;
          }
        }
      }
      RecordApis::Shared(apis) => {
        for candidate in record_apis {
          if apis.remove(candidate.api_name()) {
            apis.insert(RecordApiByName(candidate.0.clone()));

            if new_connection_metadata.is_none() {
              new_connection_metadata = Some(candidate.connection_metadata().clone());
            }
          }
        }
      }
    };

    if let Some(connection_metadata) = new_connection_metadata {
      lock.connection_metadata = connection_metadata;
    }
  }

  pub fn shutdown(&self) {
    debug!(
      "SubscriptionManager::shutdown: {}",
      self.weak_hook_handle.conn_id()
    );

    let mut subscriptions = {
      let Some(mut lock) = self.state.try_write_for(Duration::from_millis(500)) else {
        error!("Failed to acquire shutdown lock: skipping");
        return;
      };

      std::mem::take(&mut lock.subscriptions)
    };

    for subs in subscriptions.values_mut() {
      subs.shutdown();
    }
  }

  pub async fn add_record_subscription(
    &self,
    api: RecordApi,
    record: trailbase_sqlite::Value,
    user: Option<User>,
    sender: async_channel::Sender<EventCandidate>,
  ) -> Result<Arc<Subscription>, RecordError> {
    async fn get_row_id(
      api: &RecordApi,
      tenant: Option<&Tenant>,
      record: trailbase_sqlite::Value,
    ) -> Result<i64, RecordError> {
      // NOTE: It's important that the handler already did ACL checking to not allow unprivileged
      // record enumerations.
      return api
        .conn(tenant)
        .await?
        .read_query_row_get(
          format!(
            "SELECT _rowid_ FROM {table_name} WHERE \"{pk_column}\" = $1",
            table_name = api.table_name(),
            pk_column = api.record_pk_column().column.name,
          ),
          (record,),
          0,
        )
        .await
        .map_err(|err| RecordError::Internal(err.into()))?
        .ok_or(RecordError::RecordNotFound);
    }

    // First check that the requested record exists.
    let tenant = user.as_ref().and_then(|u| u.tenant.clone());
    let row_id = get_row_id(&api, tenant.as_ref(), record.clone()).await?;

    let qualified_name = api.qualified_name();
    let id = SubscriptionId::new(qualified_name, Some(row_id));

    let subscription_entry = Arc::new(Subscription {
      id: id.clone(),
      record_api_name: api.api_name().to_string(),
      user,
      sender,
      filter: Filter::PassThrough,
      candidate_seq: AtomicI64::default(),
      _handle: self.weak_hook_handle.handle()?,
    });

    self
      .state
      .write()
      .subscriptions
      .entry(qualified_name.clone())
      .or_default()
      .add(subscription_entry.clone());

    // Finally check again that the record still exists to avoid racing concurrent record deletion.
    // Otherwise, we may have installed a hook but missed the deletion event, thus orphaning a
    // subscription.
    if let Err(_err) = get_row_id(&api, tenant.as_ref(), record).await {
      self.state.write().remove_subscription(&id);
    }

    return Ok(subscription_entry);
  }

  pub async fn add_table_subscription(
    &self,
    api: RecordApi,
    user: Option<User>,
    filter: Option<ValueOrComposite>,
    sender: async_channel::Sender<EventCandidate>,
  ) -> Result<Arc<Subscription>, RecordError> {
    let filter = if let Some(filter) = filter {
      Filter::Record(qs_filter_to_record_filter(api.columns(), filter)?)
    } else {
      Filter::PassThrough
    };

    let qualified_name = api.qualified_name();

    let subscription_entry = Arc::new(Subscription {
      id: SubscriptionId::new(qualified_name, None),
      record_api_name: api.api_name().to_string(),
      user,
      sender,
      filter,
      candidate_seq: AtomicI64::default(),
      _handle: self.weak_hook_handle.handle()?,
    });

    self
      .state
      .write()
      .subscriptions
      .entry(qualified_name.clone())
      .or_default()
      .add(subscription_entry.clone());

    return Ok(subscription_entry);
  }

  pub fn matches_record_api(&self, api_name: &str, tenant: Option<&Tenant>) -> bool {
    return match &self.state.read().record_apis {
      RecordApis::PerTenant { tenant: t, api } => Some(t) == tenant && api.api_name() == api_name,
      RecordApis::Shared(apis) => {
        if tenant.is_some() {
          return false;
        }

        apis.iter().find(|api| api.api_name() == api_name).is_some()
      }
    };
  }

  pub fn is_empty_blocking(&self) -> bool {
    return self.state.read().subscriptions.is_empty();
  }

  #[cfg(test)]
  pub fn num_record_subscriptions(&self) -> usize {
    let mut count: usize = 0;
    for (_table_name, subs) in self.state.read().subscriptions.iter() {
      count += subs.num_record_subscriptions();
    }
    return count;
  }

  #[cfg(test)]
  pub fn num_table_subscriptions(&self) -> usize {
    let mut count: usize = 0;
    for (_table_name, subs) in self.state.read().subscriptions.iter() {
      count += subs.num_table_subscriptions();
    }
    return count;
  }
}

/// Broker event to various subscriptions.
fn broker(state: &mut PerConnectionStateInternal, event: CommittedEvent) {
  let CommittedEvent {
    action,
    table_name,
    row_id,
    record,
  } = event;

  // If table_metadata is missing, the config/schema must have changed, thus removing the
  // subscriptions.
  let Some(table_metadata) = state.connection_metadata.get_table(&table_name) else {
    warn!("Table {table_name:?} not found. Removing subscriptions");

    state.subscriptions.remove(&table_name);
    return;
  };

  // Check if there are any matching subscriptions and otherwise go back to listening.
  let Some(subscriptions) = state.subscriptions.get_mut(&table_name) else {
    return;
  };

  if !subscriptions.matching_subscription(row_id) {
    return;
  }

  // Build a JSON-encoded SQLite event (insert, update, delete).
  let record_and_event: Arc<EventPayload> = {
    // Join values with column names. We need index access for `record_to_json_expanded` below and
    // column-name-based access for filters, we thus use an IndexMap rather than a Vec<(String,
    // Value)> a data type. Needs to be an Arc so it can be passed to sqlite worker across
    // async boundary.
    let record: Record = record
      .into_iter()
      .enumerate()
      .map(|(idx, v)| (table_metadata.schema.columns[idx].name.clone(), v))
      .collect();

    // NOTE: We could cache has_file_columns similar to what we do for RecordApis.
    let file_metadata_sanitizer = if has_file_columns(&table_metadata.column_metadata)
      && let Some(pk_index) = table_metadata.record_pk_column
    {
      Some(build_file_metadata_sanitizer(
        &state.file_token_key,
        &QualifiedNameEscaped::new(&table_metadata.schema.name),
        &record[pk_index].1,
      ))
    } else {
      None
    };

    match record_to_json_expand(
      &table_metadata.column_metadata,
      &[],
      &record,
      None,
      file_metadata_sanitizer
        .as_ref()
        .map(|sanitizer| sanitizer as &FileMetadataSanitizer),
    ) {
      Ok(json_obj) => Arc::new(match action {
        RecordAction::Insert => EventPayload::insert(json_obj, record),
        RecordAction::Update => EventPayload::update(json_obj, record),
        RecordAction::Delete => EventPayload::delete(json_obj, record),
      }),
      Err(err) => Arc::new(EventPayload::error(&EventError {
        status: super::event::EventErrorStatus::Serialization,
        message: if cfg!(debug_assertions) {
          Some(err.to_string())
        } else {
          None
        },
      })),
    }
  };

  // First broker record subscriptions.
  subscriptions.broker(row_id, record_and_event, &mut state.buffer);
}
