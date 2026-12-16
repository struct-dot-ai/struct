//! Each repository method's statements bound over one installation's catalog: the bindings of
//! `bind.rs`, from the control statements of the catalog the installation's store opened.

include!("bind.rs");

/// The binder: the contract, and the pipeline every switch check compares with.
#[derive(Clone, Debug)]
pub struct Binder<C> {
    contract: C,
    pipeline: String,
}
