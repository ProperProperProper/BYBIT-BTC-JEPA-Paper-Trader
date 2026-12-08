/// Shared UI action messages dispatched between workspace panes and `TerminalApp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    OpenChart(String),
    OpenTicker(String),
    AddToWatchlist(String),
    /// Replace the watchlist with the exact promoted top-6 symbols.
    SyncWatchlist(Vec<String>),
    /// Load a security into every pane of a colour link group.
    LinkedSymbol(crate::layouts::Link, String),
    /// Run a command line (`AAPL OMON`, `PORT REFRESH`) without adding it to the history.
    Command(String),
    /// Open a security chart with a specific timeframe and show winning strategy buy/sell markers.
    ShowStratChart(String, tr_core::Timeframe),
}
