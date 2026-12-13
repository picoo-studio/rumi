use std::io::Read;
use std::path::Path;

use reqwest::multipart::{Form, Part};
use rumi_core::protocol::now_ms;
use serde::{Deserialize, Serialize};

use super::{random_uuid_v4, transport_error, Client, Error, PromptAttachment};

const MAX_UPLOAD_BYTES: u64 = 20 * 1024 * 1024;
const ATTACHMENTS_DIR: &str = "cloud_data/attachments/";
const NAS_ROOT: &str = "/mnt/nas/";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Uploaded {
    #[serde(default, alias = "id", alias = "file_id")]
    file_id: Option<String>,
    path: String,
}

#[derive(Serialize)]
pub(crate) struct UploadReceipt {
    #[serde(skip_serializing_if = "Option::is_none")]
    file_id: Option<String>,
    bytes: usize,
    attachment: PromptAttachment,
}

impl Client {
    pub(crate) async fn upload_attachment(
        &self,
        workspace_root: &Path,
        local_path: &Path,
        private_data: Option<&Path>,
    ) -> Result<UploadReceipt, Error> {
        let root = workspace_root.to_path_buf();
        let local = local_path.to_path_buf();
        let key = self.config.key_file.clone();
        let private_data = private_data.map(Path::to_path_buf);
        let (filename, data) = tokio::task::spawn_blocking(move || {
            read_file(&root, &local, &key, private_data.as_deref())
        })
        .await
        .map_err(|_| Error::Rejected("读取附件的任务异常退出".into()))??;
        let bytes = data.len();
        let remote_name: String = filename
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        let now = now_ms();
        let destination = format!("{ATTACHMENTS_DIR}{now}_{}_{remote_name}", random_uuid_v4()?);
        let file = Part::bytes(data)
            .file_name(filename.clone())
            .mime_str("application/octet-stream")
            .map_err(transport_error)?;
        let form = Form::new()
            .part("file", file)
            .text("path", destination)
            .text("workspaceCode", self.config.workspace.clone())
            .text("tenantCode", self.config.tenant.clone());
        let origin = self.config.page_origin();
        let response = self
            .http
            .post(format!(
                "{}/v3/max/orca/public/filesystem/upload",
                self.config.url.trim_end_matches('/')
            ))
            .query(&[("_t", now)])
            // AIDE signs the logical empty JSON body for multipart, not the file bytes.
            .headers(self.signed_headers("{}")?)
            .header("origin", &origin)
            .header("referer", format!("{origin}/"))
            .multipart(form)
            .send()
            .await
            .map_err(transport_error)?;
        let envelope = self.read_envelope(response).await?;
        let uploaded: Uploaded =
            serde_json::from_value(envelope["data"].clone()).map_err(|_| Error::Response)?;
        let path = uploaded
            .path
            .strip_prefix(NAS_ROOT)
            .unwrap_or_else(|| uploaded.path.strip_prefix('/').unwrap_or(&uploaded.path));
        if !path.strip_prefix(ATTACHMENTS_DIR).is_some_and(|name| {
            !name.trim().is_empty()
                && !name.contains(['/', '\\'])
                && !matches!(name, "." | "..")
                && !name.chars().any(char::is_control)
        }) {
            return Err(Error::Response);
        }
        Ok(UploadReceipt {
            file_id: uploaded.file_id,
            bytes,
            attachment: PromptAttachment::File {
                path: format!("{NAS_ROOT}{path}"),
                name: Some(filename),
            },
        })
    }
}

fn read_file(
    root: &Path,
    local: &Path,
    key_file: &Path,
    private_data: Option<&Path>,
) -> Result<(String, Vec<u8>), Error> {
    let root = root
        .canonicalize()
        .map_err(|_| Error::InvalidRequest("无法解析当前工作目录"))?;
    let path = root
        .join(local)
        .canonicalize()
        .map_err(|_| Error::InvalidRequest("附件路径不存在或无法访问"))?;
    let relative = path
        .strip_prefix(&root)
        .map_err(|_| Error::InvalidRequest("只能上传当前工作目录内的文件"))?;
    if let Some(private_data) = private_data {
        let private_data = private_data
            .canonicalize()
            .map_err(|_| Error::InvalidRequest("无法解析 Rumi 数据目录"))?;
        if path.starts_with(private_data) {
            return Err(Error::InvalidRequest("不能上传 Rumi 数据目录内的文件"));
        }
    }
    if relative
        .iter()
        .any(|part| part.to_string_lossy().starts_with('.'))
        || key_file.canonicalize().is_ok_and(|key| key == path)
    {
        return Err(Error::InvalidRequest(
            "不能上传隐藏目录、隐藏文件或 AIDE 凭据",
        ));
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.trim().is_empty() && !name.chars().any(char::is_control))
        .ok_or(Error::InvalidRequest("附件文件名无效"))?;
    let metadata = path
        .metadata()
        .map_err(|_| Error::InvalidRequest("无法读取附件文件信息"))?;
    if !metadata.is_file() {
        return Err(Error::InvalidRequest("附件必须是普通文件"));
    }
    if metadata.len() > MAX_UPLOAD_BYTES {
        return Err(Error::InvalidRequest("附件超过 20 MiB"));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(&path)
        .and_then(|file| file.take(MAX_UPLOAD_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|_| Error::InvalidRequest("无法读取附件文件"))?;
    if bytes.len() as u64 > MAX_UPLOAD_BYTES {
        return Err(Error::InvalidRequest("附件超过 20 MiB"));
    }
    Ok((name.into(), bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::hmac;
    use serde_json::json;
    use std::{collections::HashMap, path::PathBuf, time::Duration};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("rumi-upload-{}", random_uuid_v4().unwrap()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn uploads_multipart_with_empty_json_signature_and_returns_send_attachment() {
        let fixture = Fixture::new();
        let credentials = fixture.0.join("credentials.json");
        std::fs::write(
            &credentials,
            r#"{"token":"test-token","app_key":"test-key"}"#,
        )
        .unwrap();
        std::fs::write(fixture.0.join("report.txt"), b"fixture file contents").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut socket = BufReader::new(listener.accept().await.unwrap().0);
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("POST /v3/max/orca/public/filesystem/upload?_t="));
            let mut headers = HashMap::new();
            loop {
                line.clear();
                socket.read_line(&mut line).await.unwrap();
                if line.trim().is_empty() {
                    break;
                }
                let (name, value) = line.split_once(':').unwrap();
                headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
            }
            assert_eq!(headers["x-token"], "test-token");
            let signed = format!(
                "{{}}test-token{}{}",
                headers["x-timestamp"], headers["x-nonce"]
            );
            let expected: String = hmac::sign(
                &hmac::Key::new(hmac::HMAC_SHA256, b"test-key"),
                signed.as_bytes(),
            )
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
            assert_eq!(headers["x-sign"], expected);
            assert!(headers["content-type"].starts_with("multipart/form-data; boundary="));
            let mut bytes = vec![0; headers["content-length"].parse().unwrap()];
            socket.read_exact(&mut bytes).await.unwrap();
            let body = String::from_utf8(bytes).unwrap();
            for value in [
                "name=\"file\"; filename=\"report.txt\"",
                "fixture file contents",
                "name=\"path\"\r\n\r\ncloud_data/attachments/",
                "name=\"workspaceCode\"\r\n\r\nworkspace",
                "name=\"tenantCode\"\r\n\r\ntenant",
            ] {
                assert!(body.contains(value), "{value}");
            }
            let response = json!({
                "success": true,
                "data": {"fileId": "file_fixture", "path": "cloud_data/attachments/remote-report.txt"}
            }).to_string();
            socket.write_all(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                response.len()
            ).as_bytes()).await.unwrap();
        });
        let client = Client::new(
            super::super::Config {
                url: format!("http://{addr}"),
                workspace: "workspace".into(),
                tenant: "tenant".into(),
                portfolio: "portfolio".into(),
                portfolio_version: None,
                key_file: credentials,
            },
            Duration::from_secs(3),
        )
        .unwrap();
        let receipt = client
            .upload_attachment(&fixture.0, Path::new("report.txt"), None)
            .await
            .unwrap();
        server.await.unwrap();
        let receipt = serde_json::to_value(receipt).unwrap();
        assert_eq!(
            receipt,
            json!({
                "file_id":"file_fixture",
                "bytes":21,
                "attachment":{"type":"file","name":"report.txt","path":"/mnt/nas/cloud_data/attachments/remote-report.txt"}
            })
        );
        let attachment: PromptAttachment =
            serde_json::from_value(receipt["attachment"].clone()).unwrap();
        assert_eq!(
            attachment.message_item().unwrap()["payload"]["path"],
            receipt["attachment"]["path"]
        );
    }

    #[test]
    fn refuses_hidden_credentials_oversized_and_out_of_workspace_files() {
        let workspace = Fixture::new();
        let outside = Fixture::new();
        let credentials = workspace.0.join("credentials.json");
        let hidden = workspace.0.join(".env");
        let out = outside.0.join("elsewhere.txt");
        for path in [&credentials, &hidden, &out] {
            std::fs::write(path, b"fixture").unwrap();
            assert!(read_file(&workspace.0, path, &credentials, None).is_err());
        }
        let large = workspace.0.join("large");
        std::fs::File::create(&large)
            .unwrap()
            .set_len(MAX_UPLOAD_BYTES + 1)
            .unwrap();
        assert!(read_file(&workspace.0, &large, &credentials, None).is_err());
        let data = workspace.0.join("rumi-data");
        std::fs::create_dir(&data).unwrap();
        let private = data.join("history.json");
        std::fs::write(&private, "private data").unwrap();
        assert!(read_file(&workspace.0, &private, &credentials, Some(&data)).is_err());
    }
}
