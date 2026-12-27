//! For servers that only exist in a test. Unit tests use this as well.

/// Implements `Remote` with the methods that are given, for a test that needs no more than those. The server
/// always answers, and has no links. Whatever would change something else on it is not expected to be called.
macro_rules! stub_remote {
    ($server:ident { $($methods:tt)* }) => {
        #[async_trait]
        impl Remote for $server {
            $($methods)*

            async fn ping(&mut self) -> Result<()> {
                Ok(())
            }
            async fn resolve(&mut self, path: &RemotePath) -> Result<RemotePath> {
                Ok(path.clone())
            }
            async fn make_dir(&mut self, _: &RemotePath) -> Result<()> {
                unreachable!()
            }
            async fn rename(&mut self, _: &RemotePath, _: &RemotePath, _: bool) -> Result<()> {
                unreachable!()
            }
            async fn set_mode(&mut self, _: &RemotePath, _: u32) -> Result<()> {
                unreachable!()
            }
            async fn set_owner(&mut self, _: &RemotePath, _: (u32, u32)) -> Result<()> {
                unreachable!()
            }
            async fn write(&mut self, _: &RemotePath, _: u64) -> Result<Box<dyn RemoteWriter>> {
                unreachable!()
            }
        }
    };
}
