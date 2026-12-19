use super::*;
impl Drop for ApplicationEngine {
    fn drop(&mut self) {
        if let Some(diagnostic) = self.diagnostic.as_mut() {
            diagnostic.disposed();
        }
    }
}
