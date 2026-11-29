//! A sink's mute and monitor volume, read from its node and set the way the
//! desktop's volume controls set them: on the card's route when the sink has
//! one, so the mixer shows it, and on the node otherwise.
use pipewire as pw;
use pw::spa;
use spa::pod::{Object, Property, Value, deserialize::PodDeserializer, serialize::PodSerializer};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use super::Result;
use crate::audio::hold::{Hold, Muting, OutputMute, warn_failed};

/// The audioconvert option that applies a sink's volume and mute to its
/// monitor. It is off unless the session configures it on.
const MONITOR_VOLUMES: &str = "monitor.channel-volumes";

/// The card a sink belongs to, which only the node's own info names.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Card {
    #[default]
    Unknown,
    /// A virtual sink, muted on its node.
    None,
    /// Which of its card's devices the sink is.
    Device(i32),
}

/// The sink's state as its node and card last reported it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Controls {
    pub muted: Option<bool>,
    pub monitor_volumes: Option<bool>,
    card: Card,
    /// The index of the card's active route for this sink.
    route: Option<i32>,
}

impl Controls {
    /// Whether the mute can be set where the mixer shows it.
    pub fn settable(self) -> bool {
        match self.card {
            Card::Unknown => false,
            Card::None => true,
            Card::Device(_) => self.route.is_some(),
        }
    }
}

type CardProxy = (pw::device::DeviceListener, pw::device::Device);

/// A sink's node and card, bound while Litz watches or holds the sink.
pub struct Bound {
    pub node: u32,
    controls: Rc<Cell<Controls>>,
    // Listeners must be dropped before the proxies they were registered on.
    card: Rc<RefCell<Option<CardProxy>>>,
    _node_listener: pw::node::NodeListener,
    proxy: pw::node::Node,
}

impl Bound {
    /// Binds sink `node`; `changed` runs whenever its controls change.
    pub fn new(
        registry: &pw::registry::RegistryRc,
        node: u32,
        changed: impl Fn() + Clone + 'static,
    ) -> Result<Self> {
        let controls = Rc::new(Cell::new(Controls::default()));
        let card = Rc::new(RefCell::new(None));
        let proxy: pw::node::Node = registry.bind(&global(node, pw::types::ObjectType::Node))?;
        let node_listener = proxy
            .add_listener_local()
            .info({
                let (controls, changed) = (controls.clone(), changed.clone());
                let (card, registry) = (card.clone(), registry.clone());
                move |info| {
                    if controls.get().card != Card::Unknown {
                        return;
                    }
                    let props = info.props();
                    let found = props
                        .and_then(|props| props.get("device.id")?.parse().ok())
                        .zip(
                            props.and_then(|props| props.get("card.profile.device")?.parse().ok()),
                        );
                    let mut next = controls.get();
                    next.card = match found {
                        Some((id, device)) => {
                            match bind_card(&registry, id, device, &controls, &changed) {
                                Ok(proxy) => {
                                    card.replace(Some(proxy));
                                    Card::Device(device)
                                }
                                Err(error) => {
                                    crate::log::warning!("cannot watch the output's card: {error}");
                                    Card::None
                                }
                            }
                        }
                        None => Card::None,
                    };
                    controls.set(next);
                    changed();
                }
            })
            .param({
                let (controls, changed) = (controls.clone(), changed.clone());
                move |_, id, _, _, param| {
                    if id != spa::param::ParamType::Props {
                        return;
                    }
                    let mut next = controls.get();
                    if let Some(props) = param.and_then(object) {
                        read_props(&props, &mut next);
                    }
                    if next != controls.get() {
                        controls.set(next);
                        changed();
                    }
                }
            })
            .register();
        proxy.subscribe_params(&[spa::param::ParamType::Props]);
        Ok(Self {
            node,
            controls,
            card,
            _node_listener: node_listener,
            proxy,
        })
    }

    pub fn controls(&self) -> Controls {
        self.controls.get()
    }

    pub fn set_mute(&self, muted: bool) -> Result<()> {
        let mute = Property::new(spa::sys::SPA_PROP_mute, Value::Bool(muted));
        let controls = self.controls.get();
        if let (Card::Device(device), Some(route), Some((_, card))) =
            (controls.card, controls.route, self.card.borrow().as_ref())
        {
            let route = Value::Object(Object {
                type_: spa::sys::SPA_TYPE_OBJECT_ParamRoute,
                id: spa::sys::SPA_PARAM_Route,
                properties: vec![
                    Property::new(spa::sys::SPA_PARAM_ROUTE_index, Value::Int(route)),
                    Property::new(spa::sys::SPA_PARAM_ROUTE_device, Value::Int(device)),
                    Property::new(spa::sys::SPA_PARAM_ROUTE_props, props(vec![mute])),
                    Property::new(spa::sys::SPA_PARAM_ROUTE_save, Value::Bool(true)),
                ],
            });
            let bytes = pod(&route)?;
            card.set_param(spa::param::ParamType::Route, 0, parsed(&bytes)?);
            return Ok(());
        }
        let bytes = pod(&props(vec![mute]))?;
        self.proxy
            .set_param(spa::param::ParamType::Props, 0, parsed(&bytes)?);
        Ok(())
    }

    pub fn set_monitor_volumes(&self, on: bool) -> Result<()> {
        let params = Property::new(
            spa::sys::SPA_PROP_params,
            Value::Struct(vec![Value::String(MONITOR_VOLUMES.into()), Value::Bool(on)]),
        );
        let bytes = pod(&props(vec![params]))?;
        self.proxy
            .set_param(spa::param::ParamType::Props, 0, parsed(&bytes)?);
        Ok(())
    }
}

fn parsed(bytes: &[u8]) -> Result<&spa::pod::Pod> {
    Ok(spa::pod::Pod::from_bytes(bytes).ok_or("invalid pod")?)
}

/// What listening changed on a sink, kept until it is undone.
pub struct Held {
    pub hold: Hold,
    muting: Muting,
    /// The monitor volume option as it was before Litz turned it off;
    /// `None` until the node reports it.
    original_monitor_volumes: Option<bool>,
    bound: Bound,
}

impl Held {
    pub fn new(hold: Hold, bound: Bound) -> Self {
        Self {
            hold,
            muting: Muting::default(),
            original_monitor_volumes: None,
            bound,
        }
    }

    /// Applies the hold to what the sink last reported.
    pub fn apply(&mut self) {
        let controls = self.bound.controls();
        // A card's sink is muted through its route, which arrives apart from
        // the node; muting the node instead would hide it from the mixer.
        if let Some(muted) = controls.muted
            && controls.settable()
            && let Some(mute) = self.muting.update(muted)
        {
            warn_failed(self.bound.set_mute(mute));
        }
        if self.original_monitor_volumes.is_none() {
            self.original_monitor_volumes = controls.monitor_volumes;
            if controls.monitor_volumes == Some(true) {
                warn_failed(self.bound.set_monitor_volumes(false));
            }
        }
    }

    pub fn mute(&self) -> Option<OutputMute> {
        let muted = self.bound.controls().muted?;
        Some(OutputMute {
            muted,
            muting: self.muting,
        })
    }

    pub fn release(mut self) {
        if let Some(mute) = self.muting.release() {
            warn_failed(self.bound.set_mute(mute));
        }
        if self.original_monitor_volumes == Some(true) {
            warn_failed(self.bound.set_monitor_volumes(true));
        }
    }

    pub fn bound(&self) -> &Bound {
        &self.bound
    }
}

/// Binds card `id` to follow the index of the route that plays `device`.
fn bind_card(
    registry: &pw::registry::RegistryRc,
    id: u32,
    device: i32,
    controls: &Rc<Cell<Controls>>,
    changed: &(impl Fn() + Clone + 'static),
) -> Result<CardProxy> {
    let proxy: pw::device::Device = registry.bind(&global(id, pw::types::ObjectType::Device))?;
    let listener = proxy
        .add_listener_local()
        .param({
            let (controls, changed) = (controls.clone(), changed.clone());
            move |_, kind, _, _, param| {
                if kind != spa::param::ParamType::Route {
                    return;
                }
                let Some(route) = param.and_then(object) else {
                    return;
                };
                if int(&route, spa::sys::SPA_PARAM_ROUTE_device) == Some(device) {
                    let mut next = controls.get();
                    next.route = int(&route, spa::sys::SPA_PARAM_ROUTE_index);
                    if next != controls.get() {
                        controls.set(next);
                        changed();
                    }
                }
            }
        })
        .register();
    proxy.subscribe_params(&[spa::param::ParamType::Route]);
    Ok((listener, proxy))
}

fn global(
    id: u32,
    type_: pw::types::ObjectType,
) -> pw::registry::GlobalObject<pw::properties::PropertiesBox> {
    pw::registry::GlobalObject {
        id,
        permissions: pw::permissions::PermissionFlags::empty(),
        type_,
        version: 0,
        props: None,
    }
}

fn object(pod: &spa::pod::Pod) -> Option<Object> {
    match PodDeserializer::deserialize_any_from(pod.as_bytes()) {
        Ok((_, Value::Object(object))) => Some(object),
        _ => None,
    }
}

fn int(object: &Object, key: u32) -> Option<i32> {
    object
        .properties
        .iter()
        .find_map(|property| match property.value {
            Value::Int(value) if property.key == key => Some(value),
            _ => None,
        })
}

fn read_props(props: &Object, controls: &mut Controls) {
    for property in &props.properties {
        match (property.key, &property.value) {
            (spa::sys::SPA_PROP_mute, Value::Bool(muted)) => controls.muted = Some(*muted),
            (spa::sys::SPA_PROP_params, Value::Struct(params)) => {
                for pair in params.as_chunks::<2>().0 {
                    if let [Value::String(key), Value::Bool(on)] = pair
                        && key == MONITOR_VOLUMES
                    {
                        controls.monitor_volumes = Some(*on);
                    }
                }
            }
            _ => (),
        }
    }
}

fn props(properties: Vec<Property>) -> Value {
    Value::Object(Object {
        type_: spa::sys::SPA_TYPE_OBJECT_Props,
        id: spa::sys::SPA_PARAM_Props,
        properties,
    })
}

fn pod(value: &Value) -> Result<Vec<u8>> {
    let (bytes, _) = PodSerializer::serialize(std::io::Cursor::new(Vec::new()), value)?;
    Ok(bytes.into_inner())
}
