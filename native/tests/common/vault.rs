use crate::credentials::Store;
use crate::login::LoginError;
use std::{cell::RefCell, collections::HashMap};
#[derive(Default)]
pub struct Fake(pub RefCell<HashMap<String, String>>);
impl Store for Fake {
    fn read(&self, k: &str) -> Result<Option<String>, LoginError> {
        Ok(self.0.borrow().get(k).cloned())
    }
    fn write(&self, k: &str, v: &str) -> Result<(), LoginError> {
        self.0.borrow_mut().insert(k.into(), v.into());
        Ok(())
    }
    fn delete(&self, k: &str) -> Result<(), LoginError> {
        self.0.borrow_mut().remove(k);
        Ok(())
    }
}
