use air::{
    DefaultResolver, Id, Identity, Location, Name, Output, Request, RequestType, Resolver,
    Response, Secret,
};
use air_server::Client;
use crossfire::{AsyncRx, spsc};
use futures::{StreamExt, stream::FuturesUnordered};
use maverick_os::{Hardware, Notify};
use maverick_os::shared::{Service, Services};
use prism::air::{ContractType, Request as Message, Value};
use prism::service::{ServiceInit, Key};
use prism::traits::{self, ContractUpdate, DynInstance, DynInstances, DynPending, Update};
use serde::{Serialize, Serializer, Deserialize, Deserializer};
use tokio::sync::{Mutex, OnceCell, oneshot};

use std::collections::{HashMap, HashSet, VecDeque, hash_map::Entry};
use std::fmt::{Debug, Formatter, Result as FmtResult};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex as SyncMutex};
use std::time::Duration;

use crate::notifications::{Action, Push, Subscription};
use crate::shared::{Sharable, Shared, Snapshot};

type InstanceResponse = (
    Option<ContractUpdate>, Option<Request>, Vec<(Pending, Value, bool)>, Vec<Action>, bool,
);
type AirResponse = (Option<Location>, HashMap<RequestType, Request>);

#[derive(Clone)]
pub struct Air {
    state: Shared<AirState>,
    secret: Secret,
    network: Arc<Network>,
    notifications: Option<Box<Instance>>,
    notify: Notify,
}
impl Air {
    pub fn new(secret: Secret, hardware: &Hardware) -> Self {
        let mut air = Self {
            state: Shared::new(secret.clone()),
            secret, network: Arc::new(Network::default()), notifications: None,
            notify: hardware.notifier(),
        };
        Services::start::<AirService>(air.clone());
        air.notifications = Push::start(&air, hardware).map(Box::new);
        air
    }

    pub fn reconnect(&self) {self.network.reconnect();}
}
impl Debug for Air {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_tuple("Air").field(&self.secret.name()).finish()
    }
}
impl Air {
    fn notify(&self, notification: Action) {
        Push::notify(self.notifications.as_deref(), &self.notify, notification);
    }
    async fn resolve(&self, name: Name, timestamp: Option<u64>) -> Arc<Identity> {
        self.network.resolver.lock().await.resolve(name, timestamp).await
    }
    fn send(&self, server: Name, request: Request, bulk: bool) -> Responses {
        let priority = match &request {
            Request::Create(signed) if signed.payload.len() <= 64 * 1024 => Priority::Write,
            Request::Read(_) if bulk => Priority::Media,
            _ => Priority::Normal,
        };
        Responses {
            receiver: None, permit: None, network: self.network.clone(),
            server, request, priority, complete: false,
        }
    }
}

impl traits::Air for Air {
    fn me(&self) -> Name {self.secret.name()}
    fn root_secret(&self) -> Option<Secret> {
        (self.secret.path().is_empty()
            && self.secret.name().to_string() == self.secret.public(None).public_key().to_string())
            .then(|| self.secret.clone())
    }
    fn with_identity(&self, secret: Secret) -> Self {
        let air = Air {
            state: Shared::new(secret.clone()), secret, network: self.network.clone(),
            notifications: None, notify: self.notify.clone(),
        };
        Services::start::<AirService>(air.clone());
        air
    }
    async fn loaded(&self) {
        let mut state = self.state.clone();
        loop {
            if state.load().loaded() {return;}
            state.next().await;
        }
    }
    fn instances(&self, contract: ContractType) -> Box<dyn traits::DynInstances> {
        Box::new(Instances::new(self.clone(), contract))
    }
    fn start(&self, init: ServiceInit) {
        Services::spawn(maverick_os::shared::Key(init.key.0, init.key.1), async move {
            let mut service = init.service.await;
            loop {service.run().await; tokio::task::yield_now().await;}
        });
    }
    fn shutdown(&self, key: Key) {Services::stop(maverick_os::shared::Key(key.0, key.1))}
}
impl traits::Resolver for Air {
    fn resolve(&self, name: Name, timestamp: Option<u64>) -> traits::BoxFuture<'_, Arc<Identity>> {
        Box::pin(Air::resolve(self, name, timestamp))
    }
}
impl Resolver for Air {
    async fn resolve(&mut self, name: Name, timestamp: Option<u64>) -> Arc<Identity> {
        Air::resolve(self, name, timestamp).await
    }
}
impl Hash for Air {
    fn hash<H: Hasher>(&self, hash: &mut H) {self.secret.hash(hash)}
}

pub struct Responses {
    receiver: Option<AsyncRx<spsc::List<Response>>>,
    permit: Option<Permit>,
    network: Arc<Network>,
    server: Name,
    request: Request,
    priority: Priority,
    complete: bool,
}
impl Responses {
    async fn next(&mut self) -> Response {
        loop {
            if self.complete {std::future::pending::<()>().await;}
            if self.receiver.is_none() {
                let permit = self.network.gate(self.server).acquire(self.priority).await;
                let client = self.network.client(self.server).await;
                let receiver = client.send(self.request.clone()).await;
                self.permit = Some(permit);
                self.receiver = Some(receiver);
            }
            match self.receiver.as_mut().unwrap().recv().await {
                Ok(response) => {
                    self.permit = None;
                    self.complete = !matches!(response, Response::Read(_, None));
                    return response;
                }
                Err(_) => {
                    self.receiver = None;
                    self.permit = None;
                    log::warn!("Air response stream from {} closed before completion; reconnecting", self.server);
                    // Reuse the signed request. A committed Create is reconciled by
                    // its immutable key instead of creating another app message.
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct Instance(Shared<InstanceState>, Air, bool);
impl Instance {
    pub fn create<C: air::Contract>(air: Air, init: C::Init) -> Self {
        Instances::new(air, ContractType::new::<C>()).0
            .update(InstancesRequest::Create(Box::new(init))).unwrap()
    }
    fn open(init: InstanceInit) -> Self {
        let air = init.air.clone();
        Self(Shared::restore(init, InstanceState::restore), air, false)
    }
    pub fn notify_default(&self, enabled: bool) {
        for notification in self.0.update(InstanceRequest::NotifyDefault(enabled)).3 {
            self.1.notify(notification);
        }
    }
}
impl DynInstance for Instance {
    fn id(&self) -> Id {self.0.clone().load().instance.id()}
    fn notify(&self, enabled: bool) {
        let notifications = self.0.update(InstanceRequest::Notify(enabled)).3;
        for notification in notifications {self.1.notify(notification);}
    }
    fn notifications_enabled(&self) -> bool {self.0.clone().load().notifications.enabled()}
    fn notifications_muted(&self) -> bool {
        let instance = self.0.clone();
        let state = instance.load();
        state.notifications_configured && !state.notifications.enabled()
    }
    fn send(&mut self, message: Message) -> Box<dyn DynPending> {
        match self.0.update(InstanceRequest::Send(message)).0 {
            Some(Update::Pending(pending)) => pending,
            _ => unreachable!("Sending a message must produce a pending result"),
        }
    }
    fn share(&self, name: Name) {
        let location = self.0.clone().load().instance.location();
        self.1.state.update(AirRequest::Share(self.1.clone(), name, location));
    }
    fn pending(&self) -> Box<dyn traits::DynRef + '_> {
        let state = self.0.load();
        let instance = if self.2 {state.map(|state| state.published.as_ref())}
            else {state.map(|state| &state.instance)};
        Box::new(Snapshot(instance, |instance| instance.pending().unwrap()))
    }
    fn confirmed(&self) -> Option<Box<dyn traits::DynRef + '_>> {
        let state = self.0.load();
        let instance = if self.2 {state.map(|state| state.published.as_ref())}
            else {state.map(|state| &state.instance)};
        instance.confirmed().is_some().then(|| {
            Box::new(Snapshot(instance, |instance| instance.confirmed().unwrap()))
                as Box<dyn traits::DynRef>
        })
    }
    fn coalesced(&mut self) {self.2 = true;}
    fn next_snapshot(&mut self) -> traits::BoxFuture<'_, ()> {
        Box::pin(async {
            loop {
                if self.0.next().await.4 {
                    // One refresh reads the latest state, including other already-applied updates.
                    drop(self.0.load());
                    return;
                }
            }
        })
    }
    fn try_next(&mut self) -> Option<ContractUpdate> {
        loop {if let Some(update) = self.0.try_next()?.0 {return Some(update)}}
    }
    fn next(&mut self) -> traits::BoxFuture<'_, ContractUpdate> {
        Box::pin(async {loop {if let Some(update) = self.0.next().await.0 {return update}}})
    }
}

#[derive(Clone, Debug)]
struct Instances(Shared<InstancesState>);
impl Instances {
    fn new(air: Air, contract: ContractType) -> Self {
        if !air.state.clone().load().contracts.contains(&contract.id) {
            air.state.update(AirRequest::Register(contract.id));
        }
        let init = InstancesInit(air, contract);
        let state = Shared::local(init.clone());
        Services::start::<InstancesService>(init);
        Self(state)
    }
}
impl DynInstances for Instances {
    fn notify_new(&self, enabled: bool) {self.0.update(InstancesRequest::NotifyNew(enabled));}
    fn create(&self, init: Message) -> Box<dyn DynInstance> {
        Box::new(self.0.update(InstancesRequest::Create(init)).unwrap())
    }
    fn list(&self) -> HashMap<Id, Box<dyn DynInstance>> {
        self.0.load().0.iter().map(|(id, instance)| {
            (*id, Box::new(instance.clone()) as Box<dyn DynInstance>)
        }).collect()
    }
    fn try_next(&mut self) -> Option<Box<dyn DynInstance>> {
        loop {
            if let Some(instance) = self.0.try_next()? {return Some(Box::new(instance))}
        }
    }
    fn next(&mut self) -> traits::BoxFuture<'_, Box<dyn DynInstance>> {
        Box::pin(async {
            loop {
                if let Some(instance) = self.0.next().await {
                    return Box::new(instance) as Box<dyn DynInstance>
                }
            }
        })
    }
}

#[derive(Clone, Debug)]
struct Pending(Shared<PendingState>);
impl Pending {
    fn new(value: Value) -> Self {Self(Shared::temporary(value))}
    fn update(&self, result: Value, confirmed: bool) {self.0.clone().update((result, confirmed));}
}
impl DynPending for Pending {
    fn pending(&self) -> Box<dyn traits::DynRef + '_> {
        Box::new(Snapshot(self.0.load(), |state| &*state.0))
    }
    fn try_confirmed(&self) -> Option<Value> {
        let state = self.0.load();
        state.1.then(|| state.0.clone())
    }
    fn try_next(&mut self) -> Option<bool> {self.0.try_next()}
    fn next(&mut self) -> traits::BoxFuture<'_, bool> {Box::pin(self.0.next())}
}

#[derive(Clone)]
struct PendingState(Value, bool);
impl Debug for PendingState {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {f.debug_tuple("Pending").field(&self.1).finish()}
}
impl Sharable for PendingState {
    type Init = Value;
    type Request = (Value, bool);
    type Response = bool;

    async fn init(value: Value) -> Self {Self(value, false)}
    async fn handle(&mut self, (value, confirmed): Self::Request) -> bool {
        *self = Self(value, confirmed);
        confirmed
    }
}

#[derive(Clone, Debug)]
struct InstancesInit(Air, ContractType);
impl Hash for InstancesInit {
    fn hash<H: Hasher>(&self, hash: &mut H) {self.0.hash(hash); self.1.id.hash(hash);}
}

enum InstancesRequest {NotifyNew(bool), Create(Message), Received(Box<Instance>)}

#[derive(Clone, Debug)]
struct InstancesState(HashMap<Id, Instance>, Air, ContractType, Option<bool>);
impl Sharable for InstancesState {
    type Init = InstancesInit;
    type Request = InstancesRequest;
    type Response = Option<Instance>;

    async fn init(init: InstancesInit) -> Self {
        let catalog = init.0.state.clone();
        // Restore local content before exposing the first snapshot; services handle network sync.
        let instances = catalog.load().air.list(&init.1.id).into_iter().filter_map(|location| {
            let instance = Instance::open(InstanceInit {
                air: init.0.clone(), contract: init.1, location,
            });
            if instance.0.load().instance.pending().is_some() {Some((instance.id(), instance))}
            else {None}
        }).collect();
        InstancesState(instances, init.0, init.1, None)
    }
    async fn handle(&mut self, request: Self::Request) -> Option<Instance> {
        match request {
            InstancesRequest::NotifyNew(enabled) => {
                self.3 = Some(enabled);
                for instance in self.0.values() {instance.notify_default(enabled);}
                None
            }
            InstancesRequest::Create(value) => {
                let location = (self.2.location)(&self.1.secret, &value);
                Some(self.0.entry(Id::hash(&location)).or_insert_with(|| {
                    let init = InstanceInit {air: self.1.clone(), contract: self.2, location};
                    let instance = Instance::open(init.clone());
                    instance.1.state.update(AirRequest::Create(self.1.clone(), self.2, value));
                    if let Some(enabled) = self.3 {instance.notify_default(enabled);}
                    Services::start::<InstanceService>(init);
                    instance
                }).clone())
            }
            InstancesRequest::Received(instance) => match self.0.entry(instance.id()) {
                Entry::Vacant(entry) => {
                    if let Some(enabled) = self.3 {instance.notify_default(enabled);}
                    Some(entry.insert(*instance).clone())
                }
                Entry::Occupied(_) => None,
            },
        }
    }
}

struct InstancesService {
    catalog: Shared<AirState>,
    init: InstancesInit,
}
impl Service for InstancesService {
    type Init = InstancesInit;
    type Predicate = Location;

    async fn init(init: InstancesInit) -> Self {
        let catalog = init.0.state.clone();
        let locations = catalog.load().air.list(&init.1.id);
        let mut service = Self {catalog, init};
        for location in locations {service.handle(location).await;}
        service
    }
    async fn predicate(&mut self) -> Location {
        loop {
            if let Some(location) = self.catalog.next().await.0
                && location.contract == self.init.1.id {return location}
        }
    }
    async fn handle(&mut self, location: Location) {
        Services::start::<InstanceService>(InstanceInit {
            air: self.init.0.clone(), contract: self.init.1, location,
        });
    }
}

#[derive(Clone)]
struct InstanceInit {
    air: Air,
    contract: ContractType,
    location: Location,
}
impl Hash for InstanceInit {
    fn hash<H: Hasher>(&self, hash: &mut H) {self.air.hash(hash); self.location.hash(hash);}
}

enum InstanceRequest {
    Start, Request, Notify(bool), NotifyDefault(bool), Initialize(Box<dyn traits::DynContract>),
    Send(Message), Response(Box<Air>, air::PublicKey, Response),
}

#[derive(Clone, Debug)]
struct InstanceState {
    instance: Box<dyn traits::DynContract>,
    published: Arc<Box<dyn traits::DynContract>>,
    dirty: bool,
    pending: VecDeque<Option<Pending>>,
    notifications: Subscription,
    notifications_configured: bool,
}
impl InstanceState {
    fn restore(init: &InstanceInit, bytes: &[u8]) -> Self {
        // Postcard tuples store their fields consecutively without framing.
        let (instance, remaining) = (init.contract.restore)(bytes);
        let (pending, enabled): (usize, bool) = postcard::from_bytes(remaining).unwrap();
        let mut notifications = Subscription::new(instance.id());
        notifications.notify(enabled, None);
        Self {
            published: Arc::new(instance.clone()), instance, dirty: false,
            pending: (0..pending).map(|_| None).collect(), notifications, notifications_configured: true,
        }
    }
    fn publish(&mut self) {
        self.published = Arc::new(self.instance.clone());
        self.dirty = false;
    }
}
impl Serialize for InstanceState {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (&self.instance, self.pending.len(), self.notifications.enabled()).serialize(serializer)
    }
}
impl Sharable for InstanceState {
    type Init = InstanceInit;
    type Request = InstanceRequest;
    type Response = InstanceResponse;

    async fn init(init: InstanceInit) -> Self {
        let instance = (init.contract.receive)(init.air.secret.clone(), init.location);
        let notifications = Subscription::new(instance.id());
        Self {
            published: Arc::new(instance.clone()), instance, dirty: false,
            pending: VecDeque::new(), notifications, notifications_configured: false,
        }
    }
    async fn handle(&mut self, request: InstanceRequest) -> InstanceResponse {
        let mut pending = vec![];
        let update = match request {
            InstanceRequest::Start => {
                self.notifications.start();
                return (None, Some(self.instance.start()), vec![], vec![], false)
            }
            InstanceRequest::Request => return (None, self.instance.request(), vec![], vec![], false),
            InstanceRequest::NotifyDefault(_) if self.notifications_configured => {
                return (None, None, vec![], vec![], false);
            }
            InstanceRequest::Notify(enabled) | InstanceRequest::NotifyDefault(enabled) => {
                let changed = !self.notifications_configured || self.notifications.enabled() != enabled;
                self.notifications_configured = true;
                let notifications = self.notifications.notify(enabled, self.instance.subscription());
                return (None, None, vec![], notifications, changed)
            }
            InstanceRequest::Initialize(instance) => {
                let initialized = self.instance.pending().is_none();
                if initialized {self.instance = instance; self.publish();}
                return (None, None, vec![], vec![], initialized)
            }
            InstanceRequest::Send(message) => {
                let pending = Pending::new(self.instance.send(message));
                self.pending.push_back(Some(pending.clone()));
                self.publish();
                Update::Pending(Box::new(pending) as Box<dyn DynPending>)
            }
            InstanceRequest::Response(air, key, response) => {
                let output = self.instance.response(air.as_ref(), response).await;
                let notifications = self.notifications.response(
                    &output, (key, self.instance.location().server), self.instance.subscription(),
                );
                let (results, update, published) = match output {
                    Output::Init(results) => {
                        // Expose a new instance before its history finishes.
                        let initialized = self.published.pending().is_none();
                        if initialized {self.publish();}
                        self.dirty = true;
                        (results, Some(Update::Init), initialized)
                    }
                    Output::Created(result, results) => {
                        if let Some(Some(handle)) = self.pending.pop_front() {
                            pending.push((handle, result.clone(), true));
                        }
                        self.publish();
                        (results, Some(Update::Confirmed(result)), true)
                    }
                    Output::Read(result, results) => {
                        // Catch-up must not hide received messages behind the final subscription.
                        self.publish();
                        (results, Some(Update::Confirmed(result)), true)
                    }
                    Output::Subscribed => {
                        let published = self.dirty;
                        if published {self.publish();}
                        (vec![], None, published)
                    }
                    Output::Garbage => (vec![], None, false),
                };
                for (result, handle) in results.into_iter().zip(&self.pending) {
                    if let Some(handle) = handle {pending.push((handle.clone(), result, false));}
                }
                return (update, self.instance.request(), pending, notifications, published)
            }
        };
        (Some(update), None, pending, vec![], true)
    }
}

struct InstanceService {
    instance: Shared<InstanceState>,
    instances: Shared<InstancesState>,
    responses: Responses,
    server: Name,
    file: air::PublicKey,
    air: Air,
    bulk: bool,
    subscribed: bool,
}
impl Service for InstanceService {
    type Init = InstanceInit;
    type Predicate = InstanceRequest;

    async fn init(init: Self::Init) -> Self {
        let server = init.location.server;
        let air = init.air.clone();
        let bulk = init.contract.id == Id::hash("Media.v1");
        air.state.update(AirRequest::Subscribed(init.location, false));
        let instances = Shared::local(InstancesInit(air.clone(), init.contract));
        let instance: Shared<InstanceState> = Shared::restore(init, InstanceState::restore);
        if instance.load().instance.pending().is_some() {
            instances.update(InstancesRequest::Received(Box::new(Instance(
                instance.clone(), air.clone(), false,
            ))));
        }
        let request = instance.update(InstanceRequest::Start).1.unwrap();
        let file = match &request {Request::Read(key) => *key, Request::Create(signed) => signed.key};
        let responses = air.send(server, request, bulk);
        Self {instance, instances, responses, server, file, air, bulk, subscribed: false}
    }
    async fn predicate(&mut self) -> InstanceRequest {
        tokio::select! {
            response = self.responses.next() => {
                InstanceRequest::Response(Box::new(self.air.clone()), self.file, response)
            }
            _ = self.instance.next() => InstanceRequest::Request,
        }
    }
    async fn handle(&mut self, request: InstanceRequest) {
        let (update, request, pending, notifications, _) = self.instance.update(request);
        for (handle, result, confirmed) in pending {handle.update(result, confirmed);}
        if matches!(update, Some(Update::Init)) {
            self.instances.update(InstancesRequest::Received(Box::new(Instance(
                self.instance.clone(), self.air.clone(), false,
            ))));
        }
        for notification in notifications {self.air.notify(notification);}

        let (location, subscribed) = {
            let state = self.instance.clone();
            let state = state.load();
            (
                state.instance.location(),
                state.instance.pending().is_some() && state.instance.subscription().is_some(),
            )
        };
        if subscribed != self.subscribed {
            self.air.state.update(AirRequest::Subscribed(location, subscribed));
            self.subscribed = subscribed;
        }

        if let Some(request) = request {
            self.file = match &request {
                Request::Read(key) => *key, Request::Create(signed) => signed.key,
            };
            self.responses = self.air.send(self.server, request, self.bulk);
        }
    }
}

enum AirRequest {
    Start, Requests, Response(Air, RequestType, Response),
    Create(Air, ContractType, Message), Share(Air, Name, Location),
    Register(Id), Subscribed(Location, bool),
}

#[derive(Clone, Debug)]
struct AirState {
    air: air::Air,
    catalog: Option<HashSet<RequestType>>,
    contracts: HashSet<Id>,
    instances: HashMap<Location, bool>,
    queued: bool,
}
impl AirState {
    fn new(air: air::Air) -> AirState {
        AirState {
            air, catalog: None, contracts: HashSet::new(),
            instances: HashMap::new(), queued: false,
        }
    }
    fn loaded(&self) -> bool {
        self.catalog.as_ref().is_some_and(HashSet::is_empty) && !self.queued
            && self.instances.values().all(|subscribed| *subscribed)
    }
}
impl Serialize for AirState {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_newtype_struct("AirState", &self.air)
    }
}
impl<'de> Deserialize<'de> for AirState {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        air::Air::deserialize(deserializer).map(AirState::new)
    }
}
impl Sharable for AirState {
    type Init = Secret;
    type Request = AirRequest;
    type Response = AirResponse;

    async fn init(secret: Secret) -> Self {
        AirState::new(air::Air::new(secret).expect("Could not create the Air state"))
    }
    async fn handle(&mut self, request: AirRequest) -> AirResponse {
        let (location, requests) = match request {
            AirRequest::Start => {
                self.catalog = Some(HashSet::new());
                self.queued = false;
                (None, self.air.start())
            }
            AirRequest::Requests => {
                self.queued = false;
                (None, self.air.requests())
            }
            AirRequest::Response(mut air, kind, response) => {
                if let Some(catalog) = &mut self.catalog {catalog.remove(&kind);}
                let location = self.air.response(&mut air, kind, response).await;
                self.queued = false;
                (location, self.air.requests())
            }
            AirRequest::Create(air, contract, value) => {
                let instance = (contract.create)(&mut self.air, value);
                let location = instance.location();
                let init = InstanceInit {air, contract, location};
                let state = Shared::<InstanceState>::restore(init, InstanceState::restore);
                state.update(InstanceRequest::Initialize(instance));
                self.queued = true;
                (Some(location), HashMap::new())
            }
            AirRequest::Share(mut air, name, location) => {
                self.air.share(&mut air, name, location).await;
                self.queued = true;
                (None, HashMap::new())
            }
            AirRequest::Register(contract) => {
                if self.contracts.insert(contract) {
                    for location in self.air.list(&contract) {
                        self.instances.entry(location).or_insert(false);
                    }
                }
                (None, HashMap::new())
            }
            AirRequest::Subscribed(location, subscribed) => {
                if self.contracts.contains(&location.contract) {
                    self.instances.insert(location, subscribed);
                }
                (None, HashMap::new())
            }
        };
        if let Some(location) = location && self.contracts.contains(&location.contract) {
            self.instances.entry(location).or_insert(false);
        }
        if let Some(catalog) = &mut self.catalog {catalog.extend(requests.keys().copied());}
        (location, requests)
    }
}

struct AirService(Shared<AirState>, HashMap<RequestType, Responses>, Air);
impl Service for AirService {
    type Init = Air;
    type Predicate = AirRequest;

    async fn init(air: Air) -> Self {
        let catalog = air.state.clone();
        let requests = catalog.update(AirRequest::Start).1;
        let mut streams = HashMap::new();
        for (kind, request) in requests {streams.insert(kind, air.send(Name::orange_me(), request, false));}
        Self(catalog, streams, air)
    }
    async fn predicate(&mut self) -> AirRequest {
        let mut responses: FuturesUnordered<_> = self.1.iter_mut()
            .map(|(kind, stream)| async move {(*kind, stream.next().await)}).collect();

        tokio::select! {
            Some((kind, response)) = responses.next() => {
                AirRequest::Response(self.2.clone(), kind, response)
            }
            _ = self.0.next() => AirRequest::Requests,
        }
    }
    async fn handle(&mut self, request: AirRequest) {
        if let AirRequest::Response(_, kind, response) = &request
            && !matches!(response, Response::Read(_, None)) {self.1.remove(kind);}
        for (kind, request) in self.0.update(request).1 {
            self.1.insert(kind, self.2.send(Name::orange_me(), request, false));
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Priority {Write, Normal, Media}

struct Permit(Option<Arc<Gate>>);
impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(gate) = self.0.take() {gate.release();}
    }
}

struct GateState {
    busy: bool,
    queues: [VecDeque<oneshot::Sender<Permit>>; 3],
}

struct Gate {
    state: SyncMutex<GateState>,
}
impl Gate {
    fn new() -> Arc<Gate> {
        Arc::new(Gate {
            state: SyncMutex::new(GateState {
                busy: false,
                queues: [VecDeque::new(), VecDeque::new(), VecDeque::new()],
            }),
        })
    }

    async fn acquire(self: &Arc<Gate>, priority: Priority) -> Permit {
        let rx = {
            let mut state = self.state.lock().unwrap();
            if !state.busy {
                state.busy = true;
                return Permit(Some(self.clone()));
            }
            let (tx, rx) = oneshot::channel();
            state.queues[priority as usize].push_back(tx);
            rx
        };
        rx.await.unwrap()
    }

    fn release(self: &Arc<Gate>) {
        loop {
            let waiter = {
                let mut state = self.state.lock().unwrap();
                let next = state.queues.iter_mut().find_map(VecDeque::pop_front);
                match next {
                    Some(waiter) => waiter,
                    None => {
                        state.busy = false;
                        return;
                    }
                }
            };
            if let Err(mut permit) = waiter.send(Permit(Some(self.clone()))) {
                permit.0 = None;
            } else {
                return;
            }
        }
    }
}

#[derive(Default)]
struct Network {
    resolver: Mutex<DefaultResolver>,
    clients: SyncMutex<HashMap<Name, Arc<OnceCell<Arc<Client>>>>>,
    gates: SyncMutex<HashMap<Name, Arc<Gate>>>,
}
impl Network {
    fn gate(&self, server: Name) -> Arc<Gate> {
        self.gates.lock().unwrap().entry(server).or_insert_with(Gate::new).clone()
    }

    fn reconnect(&self) {
        for client in self.clients.lock().unwrap().values() {
            if let Some(client) = client.get() {client.reconnect();}
        }
    }

    async fn client(&self, server: Name) -> Arc<Client> {
        let client = {
            let mut clients = self.clients.lock().unwrap();
            let client = clients.entry(server).or_default();
            if client.get().is_some_and(|client| client.is_closed()) {
                *client = Arc::new(OnceCell::new());
            }
            client.clone()
        };
        client.get_or_init(async || {
            let identity = self.resolver.lock().await.resolve(server, None).await;
            let mut delay = Duration::from_millis(250);
            loop {
                match Client::new((*identity).clone(), "wss").await {
                    Ok(client) => return Arc::new(client),
                    Err(error) => log::warn!("Air connection to {server} failed: {error}"),
                }
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(10));
            }
        }).await.clone()
    }
}
