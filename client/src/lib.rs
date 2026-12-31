//! Shared interactive client. The platform window lives in the viewer binary.
#![forbid(unsafe_code)]
use anyhow::Result;
use serde_json::{Value, json};
use std::io::Write;
use xb_protocol::control::Info;
pub mod clipboard;
pub mod connection;
pub mod damage;
pub mod dlp;
pub mod drag;
pub mod files;
pub mod i18n;
pub mod interaction;
pub mod live;
pub mod pairing;
pub mod profiles;
pub mod reconnect;
pub mod scaler;
pub mod site;
pub mod timing;

pub fn info(item: &Info) -> Value {
    json!({"id":item.id.to_string(),"name":item.name,"epoch":item.epoch,
           "busy":item.busy,"live":item.live,"width":item.size.w,"height":item.size.h})
}

pub fn output(v: Value) -> Result<()> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{v}")?;
    out.flush()?;
    Ok(())
}
