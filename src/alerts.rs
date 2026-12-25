//! 通知只包含任务编号和事件类型。凭据、日志和错误原文均不外发。
use crate::{secrets::Sealer, store::Store};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{process::Stdio, sync::Arc};
use tokio::io::AsyncWriteExt;

#[derive(Serialize, Deserialize)]
pub struct Channel {
    pub kind: String,
    pub endpoint: String,
    #[serde(default)]
    pub chat: String,
}

impl Channel {
    pub fn validate(&self) -> Result<(), String> {
        let s = &self.endpoint;
        if s.is_empty()
            || s.len() > 2048
            || !s
                .bytes()
                .all(|c| c.is_ascii_graphic() && !matches!(c, b'"' | b'\\' | b'#'))
        {
            return Err("请检查通知地址或机器人令牌".into());
        }
        match self.kind.as_str() {
            "telegram" => {
                if !s.split_once(':').is_some_and(|(n, t)| {
                    !n.is_empty()
                        && n.bytes().all(|b| b.is_ascii_digit())
                        && !t.is_empty()
                        && t.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                }) || self.chat.is_empty()
                    || self.chat.len() > 100
                    || !self
                        .chat
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'@' | b'-'))
                {
                    return Err("请检查 Telegram 令牌和会话 ID".into());
                }
            }
            "wecom" | "webhook" => {
                let uri: hyper::Uri = s.parse().map_err(|_| "Webhook 地址格式不正确")?;
                if !s.starts_with("https://")
                    || uri.host().is_none()
                    || uri.authority().is_some_and(|a| a.as_str().contains('@'))
                {
                    return Err("请输入完整的 HTTPS Webhook 地址".into());
                }
                if self.kind == "wecom"
                    && !s.starts_with("https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=")
                {
                    return Err("请使用企业微信群机器人 Webhook 地址".into());
                }
            }
            _ => return Err("未知通知类型".into()),
        }
        Ok(())
    }
    fn message(&self, text: &str) -> (String, Value) {
        match self.kind.as_str() {
            "telegram" => (
                format!("https://api.telegram.org/bot{}/sendMessage", self.endpoint),
                json!({"chat_id":self.chat,"text":text}),
            ),
            "wecom" => (
                self.endpoint.clone(),
                json!({"msgtype":"text","text":{"content":text}}),
            ),
            _ => (self.endpoint.clone(), json!({"text":text})),
        }
    }

    async fn send(&self, text: &str) -> Result<(), String> {
        self.validate()?;
        let (url, data) = self.message(text);
        // 通过标准输入传入地址和正文，不把密钥放到命令行或日志，不跟随重定向。
        let config = format!("url = {}\ndata = {}\n", json!(url), json!(data.to_string()));
        let mut child = tokio::process::Command::new("curl")
            .args([
                "-q",
                "--globoff",
                "--proto",
                "=https",
                "--max-time",
                "10",
                "--connect-timeout",
                "4",
                "--max-filesize",
                "65536",
                "--silent",
                "--header",
                "Content-Type: application/json",
                "--write-out",
                "\n%{http_code}",
                "--config",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| "无法启动通知客户端")?;
        child
            .stdin
            .take()
            .ok_or("无法写入通知")?
            .write_all(config.as_bytes())
            .await
            .map_err(|_| "写入通知失败")?;
        let out = child.wait_with_output().await.map_err(|_| "发送通知失败")?;
        let body = String::from_utf8_lossy(&out.stdout);
        let (reply, status) = body.rsplit_once('\n').unwrap_or_default();
        if !out.status.success() || !status.starts_with('2') {
            return Err("通知未送达，请检查网络、地址与授权".into());
        }
        let result = serde_json::from_str::<Value>(reply).unwrap_or_default();
        if (self.kind == "wecom" && result["errcode"] != 0)
            || (self.kind == "telegram" && result["ok"] != true)
        {
            return Err("机器人拒绝通知，请检查参数".into());
        }
        Ok(())
    }
}

pub fn load(store: &Store, sealer: &Sealer) -> Result<Option<Channel>, String> {
    store
        .alerts_secret()?
        .map(|s| serde_json::from_str(&sealer.open(&s)?).map_err(|_| "通知配置异常".into()))
        .transpose()
}
pub async fn deliver(store: &Store, sealer: &Sealer, event: &str) -> Result<(), String> {
    let channel = load(store, sealer)?.ok_or("请先保存通知配置")?;
    let msg = format!(
        "QuantumArk · {event} · {}",
        chrono::Local::now().format("%Y-%m-%d %H:%M")
    );
    let result = channel.send(&msg).await;
    store.set_setting(
        "alert_result",
        &format!(
            "{} · {}",
            chrono::Local::now().format("%m-%d %H:%M"),
            if result.is_ok() {
                "已送达"
            } else {
                "发送失败"
            }
        ),
    )?;
    result
}
pub fn notify(store: &Arc<Store>, sealer: &Arc<Sealer>, event: String) {
    if !matches!(store.alerts_secret(), Ok(Some(_))) {
        return;
    }
    let (store, sealer) = (store.clone(), sealer.clone());
    tokio::spawn(async move {
        if deliver(&store, &sealer, &event).await.is_err() {
            tracing::warn!("通知未送达，请检查通知配置")
        }
    });
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn 地址校验与消息格式() {
        let mut c = Channel {
            kind: "webhook".into(),
            endpoint: "http://example.org".into(),
            chat: String::new(),
        };
        assert!(c.validate().is_err());
        c.endpoint = "https://example.org/\nurl=bad".into();
        assert!(c.validate().is_err());
        c.endpoint = "https://example.org/post".into();
        c.validate().unwrap();
        assert_eq!(c.message("备份失败").1, json!({"text":"备份失败"}));
        c.kind = "wecom".into();
        assert!(c.validate().is_err());
        c.endpoint = "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=example".into();
        c.validate().unwrap();
        assert_eq!(c.message("冷却").1["text"]["content"], "冷却");
        c.kind = "telegram".into();
        c.endpoint = "123:abc-def".into();
        c.chat = "-122".into();
        c.validate().unwrap();
        assert_eq!(c.message("消息").1["chat_id"], "-122");
    }
}
