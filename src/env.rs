//! Typed configuration: vars parsed once per isolate by `girls_core::config` (override policy
//! applied there), secrets read on demand and never logged.

use std::cell::RefCell;
use std::rc::Rc;

use girls_core::config::Config;
use worker::Env;

use crate::log;

thread_local! {
    static CONFIG: RefCell<Option<Rc<Config>>> = const { RefCell::new(None) };
}

/// A var as a string (`None` when unset).
pub fn var(env: &Env, name: &str) -> Option<String> {
    env.var(name).ok().map(|v| v.to_string())
}

/// A secret (`None` when unset or empty). The value never reaches a log line.
pub fn secret(env: &Env, name: &str) -> Option<String> {
    env.secret(name)
        .ok()
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
}

/// The configuration of this deployment. Vars cannot change inside an isolate, so they are parsed
/// once; configuration problems are logged once per isolate as ERROR (`🛑 …`) and the default is used.
pub fn config(env: &Env) -> Rc<Config> {
    if let Some(cfg) = CONFIG.with(|c| c.borrow().clone()) {
        log::set_threshold(cfg.log_level);
        return cfg;
    }
    let (cfg, issues) = Config::from_lookup(|name| var(env, name));
    log::set_threshold(cfg.log_level);
    for issue in &issues {
        log::error(issue.log_text());
    }
    let cfg = Rc::new(cfg);
    CONFIG.with(|c| *c.borrow_mut() = Some(cfg.clone()));
    cfg
}
