//! Depth core server protocol, generated from `depth.proto`. Shared by the server and Depth clients (relay mode).
//! Records are varint-length-delimited (`prost::Message::encode_length_delimited`) inside frames (`frame`).
pub mod frame;
pub mod hist;

include!(concat!(env!("OUT_DIR"), "/depth.rs"));

pub use record::Ev;

fn ex_name<S: serde::Serializer>(v: &i32, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(Exchange::try_from(*v).map_or("?", |e| e.as_str_name()))
}
fn market_name<S: serde::Serializer>(v: &i32, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(Market::try_from(*v).map_or("?", |m| m.as_str_name()))
}

impl Ev {
    /// The oneof field name; the same names as `depth::Event::kind`.
    pub fn kind(&self) -> &'static str {
        match self {
            Ev::Trade(_) => "trade", Ev::Book(_) => "book", Ev::Bbo(_) => "bbo", Ev::Mark(_) => "mark", Ev::Forward(_) => "forward",
            Ev::Oi(_) => "oi", Ev::Liq(_) => "liq", Ev::Ls(_) => "ls", Ev::Greeks(_) => "greeks", Ev::Optinfo(_) => "optinfo",
            Ev::Borrow(_) => "borrow", Ev::Counts(_) => "counts", Ev::Orders(_) => "orders", Ev::Orderfill(_) => "orderfill",
            Ev::ReplayDone(_) => "replay_done", Ev::Gap(_) => "gap", Ev::Dict(_) => "dict", Ev::Bar(_) => "bar",
            Ev::ReplayDoneV2(_) => "replay_done_v2", Ev::Hello(_) => "hello", Ev::Funding(_) => "funding", Ev::File(_) => "file", Ev::Heat(_) => "heat", Ev::Liqs(_) => "liqs",
            Ev::Flow(_) => "flow", Ev::Algo(_) => "algo", Ev::Opt(_) => "opt", Ev::Agg(_) => "agg", Ev::Signal(_) => "signal",
            Ev::Micro(_) => "micro", Ev::Pairs(_) => "pairs", Ev::Term(_) => "term", Ev::Surface(_) => "surface", Ev::Cal(_) => "cal",
            Ev::Resub(_) => "resub", Ev::Ticker(_) => "ticker", Ev::Tickers(_) => "tickers", Ev::Earn(_) => "earn", Ev::KeyAck(_) => "key_ack",
        }
    }

    /// Topic class (design 5.2, A21): 0 fast (trade, liq), 1 book, 2 slow (everything else), 3 bbo.
    pub fn class(&self) -> u8 {
        match self {
            Ev::Trade(_) | Ev::Liq(_) => 0,
            // A29: a venue's ticker push is a latest value like bbo, ring-only, never stored (the collector folds it into Tickers)
            Ev::Bbo(_) | Ev::Ticker(_) => 3,
            Ev::Book(_) | Ev::Counts(_) | Ev::Orders(_) | Ev::Orderfill(_) => 1,
            _ => 2,
        }
    }
}

/// Topic class of a kind name (`Ev::class` by name), for request filters.
pub fn class_of(kind: &str) -> u8 {
    match kind { "trade" | "liq" => 0, "book" | "counts" | "orders" | "orderfill" => 1, "bbo" | "ticker" => 3, _ => 2 }
}
