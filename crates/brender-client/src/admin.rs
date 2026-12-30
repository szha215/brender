use brender_protocol::{
    client::{
        DeployStepRequest, GoBackRequest, ImageRequest, ImagesAnswer, KeyAnswer, KeyList,
        KeyRequest, LimitsAnswer, LimitsRequest, NewKeyAnswer, PauseRequest, PoolOrderRequest,
        ProjectAnswer, ProjectList, ProjectRequest, StatusAnswer,
    },
    types::{KeyId, PoolId, ProjectId, SlotNumber},
};

use crate::{BrenderApi, CallPolicy, Result, Retry, api::RequestKind};

impl BrenderApi {
    fn once(&self) -> Self {
        self.with_policy(CallPolicy {
            retry: Retry::Never,
            ..self.policy
        })
    }

    pub async fn admin_status(&self) -> Result<StatusAnswer> {
        self.call(self.get("admin/status"), RequestKind::Idempotent)
            .await
    }

    pub async fn admin_list_projects(&self) -> Result<ProjectList> {
        self.call(self.get("admin/projects"), RequestKind::Idempotent)
            .await
    }

    pub async fn admin_create_project(&self, request: &ProjectRequest) -> Result<ProjectAnswer> {
        self.call(
            self.post("admin/projects").json(request),
            RequestKind::Idempotent,
        )
        .await
    }

    pub async fn admin_set_pool_order(
        &self,
        project_id: &ProjectId,
        request: &PoolOrderRequest,
    ) -> Result<ProjectAnswer> {
        self.call(
            self.put_api(&format!("admin/projects/{project_id}/pool-order"))
                .json(request),
            RequestKind::Idempotent,
        )
        .await
    }

    pub async fn admin_list_keys(&self) -> Result<KeyList> {
        self.call(self.get("admin/keys"), RequestKind::Idempotent)
            .await
    }

    pub async fn admin_create_key(&self, request: &KeyRequest) -> Result<NewKeyAnswer> {
        self.once()
            .call(
                self.post("admin/keys").json(request),
                RequestKind::Reconcile,
            )
            .await
    }

    pub async fn admin_revoke_key(&self, key_id: &KeyId) -> Result<KeyAnswer> {
        self.call(
            self.post(&format!("admin/keys/{key_id}/revoke")),
            RequestKind::Idempotent,
        )
        .await
    }

    pub async fn admin_set_limits(&self, request: &LimitsRequest) -> Result<LimitsAnswer> {
        self.once()
            .call(
                self.put_api("admin/limits").json(request),
                RequestKind::Reconcile,
            )
            .await
    }

    pub async fn admin_pause(&self, request: &PauseRequest) -> Result<StatusAnswer> {
        self.once()
            .call(
                self.post("admin/pause").json(request),
                RequestKind::Reconcile,
            )
            .await
    }

    pub async fn admin_resume(&self) -> Result<StatusAnswer> {
        self.once()
            .call(self.post("admin/resume"), RequestKind::Reconcile)
            .await
    }

    pub async fn admin_read_images(&self, pool: &PoolId) -> Result<ImagesAnswer> {
        self.call(
            self.get(&format!("admin/pools/{pool}/images")),
            RequestKind::Idempotent,
        )
        .await
    }

    pub async fn admin_hold_image_slot(
        &self,
        pool: &PoolId,
        request: &ImageRequest,
    ) -> Result<ImagesAnswer> {
        self.call(
            self.post(&format!("admin/pools/{pool}/images"))
                .json(request),
            RequestKind::Idempotent,
        )
        .await
    }

    pub async fn admin_image_ready(
        &self,
        pool: &PoolId,
        slot: SlotNumber,
        request: &DeployStepRequest,
    ) -> Result<ImagesAnswer> {
        self.call(
            self.post(&format!("admin/pools/{pool}/images/{slot}/ready"))
                .json(request),
            RequestKind::Idempotent,
        )
        .await
    }

    pub async fn admin_make_image_default(
        &self,
        pool: &PoolId,
        slot: SlotNumber,
        request: &DeployStepRequest,
    ) -> Result<ImagesAnswer> {
        self.call(
            self.post(&format!("admin/pools/{pool}/images/{slot}/default"))
                .json(request),
            RequestKind::Idempotent,
        )
        .await
    }

    pub async fn admin_release_image_slot(
        &self,
        pool: &PoolId,
        slot: SlotNumber,
        request: &DeployStepRequest,
    ) -> Result<ImagesAnswer> {
        self.call(
            self.post(&format!("admin/pools/{pool}/images/{slot}/release"))
                .json(request),
            RequestKind::Idempotent,
        )
        .await
    }

    pub async fn admin_go_back_image(
        &self,
        pool: &PoolId,
        request: &GoBackRequest,
    ) -> Result<ImagesAnswer> {
        self.call(
            self.post(&format!("admin/pools/{pool}/images/go-back"))
                .json(request),
            RequestKind::Idempotent,
        )
        .await
    }
}
