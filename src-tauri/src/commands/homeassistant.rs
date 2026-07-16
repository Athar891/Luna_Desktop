use crate::homeassistant::{self, mock};
use serde::Serialize;

#[derive(Serialize)]
pub struct MockHaInfo {
    pub url: String,
    pub token: String,
}

#[tauri::command]
pub fn start_mock_home_assistant() -> Result<MockHaInfo, String> {
    let port = mock::start()?;
    Ok(MockHaInfo { url: format!("http://127.0.0.1:{port}"), token: mock::MOCK_TOKEN.to_string() })
}

#[tauri::command]
pub async fn test_home_assistant_connection(ha_url: String, ha_token: String) -> Result<bool, String> {
    let client = reqwest::Client::new();
    homeassistant::check_connection(&client, &ha_url, &ha_token).await
}
