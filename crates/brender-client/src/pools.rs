use brender_protocol::client::PoolsAnswer;

use crate::{BrenderApi, Result, api::Retry};

impl BrenderApi {
    pub async fn list_pools(&self) -> Result<PoolsAnswer> {
        self.call(self.get("pools"), Retry::Idempotent).await
    }
}
