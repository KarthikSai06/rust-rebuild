use anyhow::Result;

pub async fn send_message(token: &str, chat_id: &str, text: &str) -> Result<()> {
    if token.is_empty() || chat_id.is_empty() {
        return Ok(()); // Telegram not configured
    }

    let url = format!("https://api.telegram.org/bot{}/sendMessage", token);
    let body = serde_json::json!({
        "chat_id": chat_id,
        "text": text,
        "parse_mode": "Markdown",
        "disable_web_page_preview": true,
    });

    let client = reqwest::Client::new();
    let resp = client.post(&url).json(&body).send().await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        tracing::warn!("[telegram] Send failed: {} — {}", status, body);
    } else {
        tracing::info!("[telegram] Notification sent");
    }
    Ok(())
}
