//! Identity of the local control caller.
//! Windows named-pipe requests set this from the client token.
//! Other platforms use the process user, which the Unix socket already
//! restricts to the agent owner or root.

use std::cell::RefCell;

#[derive(Clone, Debug)]
pub struct Caller {
    pub sid: String,
    pub name: String,
    /// Elevated member of Administrators (Windows) or root (Unix).
    pub admin: bool,
}

thread_local! {
    static CALLER: RefCell<Option<Caller>> = const { RefCell::new(None) };
}

pub fn set_caller(caller: Caller) {
    CALLER.with(|slot| *slot.borrow_mut() = Some(caller));
}

pub fn clear_caller() {
    CALLER.with(|slot| *slot.borrow_mut() = None);
}

pub fn current_caller() -> Caller {
    if let Some(caller) = CALLER.with(|slot| slot.borrow().clone()) {
        return caller;
    }
    let name = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "user".into());
    // In-process use (the orangefs-client CLI, tests, installer actions):
    // the process user. Admin rights are not assumed.
    Caller {
        sid: name.clone(),
        name,
        admin: false,
    }
}
