//! BTCUSDT account/order boundary for the desktop shell.
pub use tr_broker::BrokerClient;
pub use tr_broker::client;
pub use tr_broker::demo;
pub use tr_broker::demo::{ACCOUNT_ID, DemoBook, Event, STARTING_CASH};
pub use tr_broker::model;
pub use tr_broker::trading;
pub use tr_broker::trading::{
    Amount, Capability, OrderPreview, OrderRequest, OrderType, PlaceError, Side, TimeInForce,
};
pub use tr_broker::{ACTIVITY_DAYS, ORDER_DAYS};
pub use tr_broker::{Account, Activity, Credentials, InstrumentKind, Order, Portfolio, Position, SecretStore};
