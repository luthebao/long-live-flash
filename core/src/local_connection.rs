use crate::avm1::Object as Avm1Object;
use crate::avm1::globals::local_connection::LocalConnection as Avm1LocalConnectionObject;
use crate::avm2::Domain as Avm2Domain;
use crate::avm2::object::LocalConnectionObject;
use crate::context::UpdateContext;
use crate::external::{ExternalInterface, Value as ExtValue};
use crate::string::AvmString;
use flash_lso::types::Value as AmfValue;
use fnv::FnvHashMap;
use gc_arena::Collect;
use gc_arena::collect::Trace;
use llflash_macros::istr;
use llflash_wstr::{WStr, WString};
use std::borrow::Cow;
use std::collections::BTreeMap;

/// Convert AMF value (from flash-lso) to the external interface intermediate format.
fn amf_to_ext(v: AmfValue) -> ExtValue {
    match v {
        AmfValue::Number(n) => ExtValue::Number(n),
        AmfValue::Bool(b) => ExtValue::Bool(b),
        AmfValue::String(s) => ExtValue::String(s),
        AmfValue::Null => ExtValue::Null,
        AmfValue::Undefined => ExtValue::Undefined,
        AmfValue::Integer(i) => ExtValue::Number(i as f64),
        AmfValue::ECMAArray(_, _, elements, _) => {
            ExtValue::List(elements.into_iter().map(|e| amf_to_ext(e.value().clone())).collect())
        }
        AmfValue::StrictArray(_, values) => {
            ExtValue::List(values.into_iter().map(|v| amf_to_ext((*v).clone())).collect())
        }
        AmfValue::VectorInt(values, _) => ExtValue::List(values.into_iter().map(|v| ExtValue::Number(v as f64)).collect()),
        AmfValue::VectorUInt(values, _) => ExtValue::List(values.into_iter().map(|v| ExtValue::Number(v as f64)).collect()),
        AmfValue::VectorDouble(values, _) => ExtValue::List(values.into_iter().map(ExtValue::Number).collect()),
        AmfValue::VectorObject(_, values, _, _) => {
            ExtValue::List(values.into_iter().map(|v| amf_to_ext((*v).clone())).collect())
        }
        AmfValue::Object(_, elements, _) => {
            let mut map = BTreeMap::new();
            for el in elements {
                map.insert(el.name.to_string(), amf_to_ext((*el.value).clone()));
            }
            ExtValue::Object(map)
        }
        AmfValue::Dictionary(_, pairs, _) => {
            let mut map = BTreeMap::new();
            for (k, v) in pairs {
                let key_str = match amf_to_ext((*k).clone()) {
                    ExtValue::String(s) => s,
                    ExtValue::Number(n) => n.to_string(),
                    ExtValue::Bool(b) => b.to_string(),
                    _ => "key".to_string(),
                };
                map.insert(key_str, amf_to_ext((*v).clone()));
            }
            ExtValue::Object(map)
        }
        AmfValue::Date(ts, _) => ExtValue::Number(ts),
        AmfValue::XML(s, _) => ExtValue::String(s),
        AmfValue::AMF3(v) => amf_to_ext((*v).clone()),
        AmfValue::Amf3ObjectReference(_) => ExtValue::Undefined,
        AmfValue::Custom(_, elements, _) => {
            let mut map = BTreeMap::new();
            for el in elements {
                map.insert(el.name.to_string(), amf_to_ext((*el.value).clone()));
            }
            ExtValue::Object(map)
        }
        AmfValue::Reference(_) => ExtValue::Undefined,
        AmfValue::Unsupported => ExtValue::Undefined,
        AmfValue::ByteArray(_) => {
            // Not representable in the external format for our use case
            ExtValue::String(String::new())
        }
    }
}

/// Page-side function a hosting page may define to receive LocalConnection
/// messages that no movie in this player instance is listening for.
pub const HOST_RECEIVER_NAME: &str = "__llflashLocalConnection";

#[derive(Clone, Collect)]
#[collect(no_drop)]
pub enum LocalConnectionKind<'gc> {
    Avm2(Avm2Domain<'gc>, LocalConnectionObject<'gc>),
    Avm1(Avm1Object<'gc>),
}

impl<'gc> From<(Avm2Domain<'gc>, LocalConnectionObject<'gc>)> for LocalConnectionKind<'gc> {
    fn from(obj: (Avm2Domain<'gc>, LocalConnectionObject<'gc>)) -> Self {
        Self::Avm2(obj.0, obj.1)
    }
}

impl<'gc> From<Avm1Object<'gc>> for LocalConnectionKind<'gc> {
    fn from(obj: Avm1Object<'gc>) -> Self {
        Self::Avm1(obj)
    }
}

impl<'gc> LocalConnectionKind<'gc> {
    pub fn send_status(&self, status: AvmString<'gc>, context: &mut UpdateContext<'gc>) {
        match self {
            LocalConnectionKind::Avm2(_domain, object) => {
                object.send_status(context, status);
            }
            LocalConnectionKind::Avm1(object) => {
                if let Err(e) = Avm1LocalConnectionObject::send_status(context, *object, status) {
                    tracing::error!("Unhandled AVM1 error during LocalConnection onStatus: {e}");
                }
            }
        }
    }

    pub fn run_method(
        &self,
        context: &mut UpdateContext<'gc>,
        method_name: AvmString<'gc>,
        arguments: Vec<AmfValue>,
    ) {
        match self {
            LocalConnectionKind::Avm2(domain, object) => {
                object.run_method(context, *domain, method_name, arguments);
            }
            LocalConnectionKind::Avm1(object) => {
                if let Err(e) =
                    Avm1LocalConnectionObject::run_method(context, *object, method_name, arguments)
                {
                    tracing::error!("Unhandled AVM1 error during LocalConnection onStatus: {e}");
                }
            }
        }
    }
}

#[derive(Collect)]
#[collect(no_drop)]
pub struct QueuedMessage<'gc> {
    source: LocalConnectionKind<'gc>,
    kind: QueuedMessageKind<'gc>,
}

#[derive(Collect)]
#[collect(no_drop)]
pub enum QueuedMessageKind<'gc> {
    /// The send had no listener at send time. The message is kept so delivery
    /// can still offer it to a host-provided receiver.
    Failure {
        #[collect(require_static)]
        connection_name: WString,
        method_name: AvmString<'gc>,
        #[collect(require_static)]
        arguments: Vec<AmfValue>,
    },
    Message {
        #[collect(require_static)]
        connection_name: WString,
        method_name: AvmString<'gc>,
        #[collect(require_static)]
        arguments: Vec<AmfValue>,
    },
}

impl<'gc> QueuedMessageKind<'gc> {
    pub fn deliver(self, source: LocalConnectionKind<'gc>, context: &mut UpdateContext<'gc>) {
        match self {
            QueuedMessageKind::Message {
                connection_name,
                method_name,
                arguments,
            } => {
                if let Some(receiver) = context.local_connections.find_listener(&connection_name) {
                    source.send_status(istr!(context, "status"), context);
                    receiver.run_method(context, method_name, arguments);
                } else if Self::deliver_to_host(&connection_name, method_name, &arguments, context) {
                    source.send_status(istr!(context, "status"), context);
                } else {
                    source.send_status(istr!(context, "error"), context);
                }
            }
            QueuedMessageKind::Failure {
                connection_name,
                method_name,
                arguments,
            } => {
                if Self::deliver_to_host(&connection_name, method_name, &arguments, context) {
                    source.send_status(istr!(context, "status"), context);
                } else {
                    source.send_status(istr!(context, "error"), context);
                }
            }
        }
    }

    /// Offer a message to a receiver living outside the player.
    ///
    /// The original hosting ran the sound player as a separate Flash process, so a
    /// message with no listener inside the movie is not necessarily undeliverable -
    /// the page may implement the receiver. Returns whether the host took it.
    fn deliver_to_host(
        connection_name: &WStr,
        method_name: AvmString<'gc>,
        arguments: &[AmfValue],
        context: &mut UpdateContext<'gc>,
    ) -> bool {
        if !context.external_interface.available() {
            return false;
        }

        let mut host_args = Vec::with_capacity(arguments.len() + 2);
        host_args.push(ExtValue::String(connection_name.to_string()));
        host_args.push(ExtValue::String(method_name.to_string()));
        host_args.extend(arguments.iter().cloned().map(amf_to_ext));

        matches!(
            ExternalInterface::call_method(context, HOST_RECEIVER_NAME, &host_args),
            ExtValue::Bool(true)
        )
    }
}

/// An opaque handle to an actively listening LocalConnection.
/// Owning this handle represents ownership of a LocalConnection;
/// However, a LocalConnection must be manually closed, you can't just Drop this handle.
#[derive(Debug)]
pub struct LocalConnectionHandle(WString);

/// Manages the collection of local connections.
pub struct LocalConnections<'gc> {
    connections: FnvHashMap<WString, LocalConnectionKind<'gc>>,
    messages: Vec<QueuedMessage<'gc>>,
}

// TODO(moulins): use gc_arena::Static to avoid unsafe impl?
unsafe impl<'gc> Collect<'gc> for LocalConnections<'gc> {
    fn trace<C: Trace<'gc>>(&self, cc: &mut C) {
        for (_, v) in self.connections.iter() {
            cc.trace(v);
        }
        cc.trace(&self.messages);
    }
}

impl<'gc> LocalConnections<'gc> {
    pub fn empty() -> Self {
        Self {
            connections: Default::default(),
            messages: Default::default(),
        }
    }

    pub fn connect<C: Into<LocalConnectionKind<'gc>>>(
        &mut self,
        domain: &str,
        connection: C,
        name: &WStr,
    ) -> Option<LocalConnectionHandle> {
        let key = if name.starts_with(b'_') {
            name.to_ascii_lowercase()
        } else {
            let mut key = WString::from_utf8(Self::get_superdomain(domain));
            key.push_char(':');
            key.push_str(name);
            key.make_ascii_lowercase();
            key
        };

        if self.connections.contains_key(&key) {
            None
        } else {
            self.connections.insert(key.to_owned(), connection.into());
            Some(LocalConnectionHandle(key))
        }
    }

    pub fn close(&mut self, handle: LocalConnectionHandle) {
        self.connections.remove(&handle.0);
    }

    pub fn send<C: Into<LocalConnectionKind<'gc>>>(
        &mut self,
        domain: &str,
        source: C,
        connection_name: AvmString<'gc>,
        method_name: AvmString<'gc>,
        arguments: Vec<AmfValue>,
    ) {
        // There's two checks for "is connected":
        // 1 - At `send()` time, if there's no connections, just immediately queue up a failure
        // 2 - At `update_connections()` time, if the connection couldn't be found, queue up a failure
        // Even if one becomes available between send and update, it won't be used
        // Similarly, if one becomes unavailable between send and update, it'll error
        // If something *else* takes its place between send and update, it'll use that instead

        let mut connection_name = connection_name.to_ascii_lowercase();
        if !connection_name.contains(b':') && !connection_name.starts_with(b'_') {
            let mut result = WString::from_utf8(Self::get_superdomain(domain));
            result.push_char(':');
            result.push_str(&connection_name);
            connection_name = result;
        }

        let kind = if self.find_listener(&connection_name).is_some() {
            QueuedMessageKind::Message {
                connection_name,
                method_name,
                arguments,
            }
        } else {
            QueuedMessageKind::Failure {
                connection_name,
                method_name,
                arguments,
            }
        };
        self.messages.push(QueuedMessage {
            source: source.into(),
            kind,
        });
    }

    fn find_listener(&self, name: &WStr) -> Option<LocalConnectionKind<'gc>> {
        self.connections.get(name).cloned()
    }

    pub fn update_connections(context: &mut UpdateContext<'gc>) {
        if context.local_connections.messages.is_empty() {
            return;
        }

        for message in std::mem::take(&mut context.local_connections.messages) {
            message.kind.deliver(message.source, context);
        }
    }

    pub fn get_domain(url: &str) -> Cow<'static, str> {
        if let Ok(url) = url::Url::parse(url) {
            if url.scheme() == "file" {
                Cow::Borrowed("localhost")
            } else if let Some(domain) = url.domain() {
                Cow::Owned(domain.to_owned())
            } else {
                // no domain?
                Cow::Borrowed("localhost")
            }
        } else {
            tracing::error!("LocalConnection: Unable to parse movie URL: {url}");
            Cow::Borrowed("unknown") // this is surely an error but it'll hopefully highlight this case in issues for us
        }
    }

    pub fn get_superdomain(domain: &str) -> &str {
        domain.rsplit_once('.').map(|(_, b)| b).unwrap_or(domain)
    }
}
