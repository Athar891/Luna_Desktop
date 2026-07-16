pub mod mock;

pub fn domain_of(device: &str) -> Result<&str, String> {
    device.split_once('.').map(|(d, _)| d).ok_or_else(|| format!("\"{device}\" doesn't look like a Home Assistant entity id"))
}

pub async fn call_service(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    domain: &str,
    service: &str,
    entity_id: &str,
) -> Result<(), String> {
    let url = format!("{}/api/services/{}/{}", base_url.trim_end_matches('/'), domain, service);
    let resp = client
        .post(&url)
        .bearer_auth(token)
        .json(&serde_json::json!({ "entity_id": entity_id }))
        .send()
        .await
        .map_err(|e| format!("Couldn't reach Home Assistant at {base_url}: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("Home Assistant rejected the request (HTTP {})", resp.status().as_u16()));
    }
    Ok(())
}

pub async fn check_connection(client: &reqwest::Client, base_url: &str, token: &str) -> Result<bool, String> {
    let url = format!("{}/api/", base_url.trim_end_matches('/'));
    let resp = client.get(&url).bearer_auth(token).send().await.map_err(|e| e.to_string())?;
    Ok(resp.status().is_success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domain_of_splits_on_first_dot() {
        assert_eq!(domain_of("light.living_room").unwrap(), "light");
    }

    #[test]
    fn domain_of_rejects_bare_word() {
        assert!(domain_of("livingroom").is_err());
    }
}
