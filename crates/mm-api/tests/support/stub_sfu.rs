//! A media server that says yes to everything: for tests that start broadcasts.

use mm_sfu::{
    CreateRoomRequest, ParticipantInfo, ParticipantPermissions, RoomStats, SfuAdapter, SfuError,
    SfuRoom, SfuToken,
};

pub struct StubSfu;

#[async_trait::async_trait]
impl SfuAdapter for StubSfu {
    fn name(&self) -> &str {
        "stub"
    }
    async fn health_check(&self) -> Result<(), SfuError> {
        Ok(())
    }
    async fn create_room(&self, req: CreateRoomRequest) -> Result<SfuRoom, SfuError> {
        Ok(SfuRoom { sfu_room_id: req.name.clone(), name: req.name, num_participants: 0 })
    }
    async fn delete_room(&self, _: &str) -> Result<(), SfuError> {
        Ok(())
    }
    async fn generate_token(
        &self,
        _: &SfuRoom,
        _: &ParticipantInfo,
        _: ParticipantPermissions,
    ) -> Result<SfuToken, SfuError> {
        Ok(SfuToken { token: "t".into(), url: "ws://stub".into() })
    }
    async fn remove_participant(&self, _: &str, _: &str) -> Result<(), SfuError> {
        Ok(())
    }
    async fn list_participants(&self, _: &str) -> Result<Vec<ParticipantInfo>, SfuError> {
        Ok(vec![])
    }
    async fn room_stats(&self, id: &str) -> Result<RoomStats, SfuError> {
        Ok(RoomStats {
            sfu_room_id: id.to_string(),
            num_participants: 0,
            num_publishers: 0,
            num_subscribers: 0,
        })
    }
}
