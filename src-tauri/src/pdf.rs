use base64::Engine;
use serde_json::{json, Value};
use std::io::Write;
use std::process::{Command, Stdio};

/// Convert an Anthropic `type: "document"` (`application/pdf`) block into text + optional PNG images.
/// Returns `(replacement_blocks, pages_rendered_count)`.
pub fn convert_pdf_document_block(
    block: &Value,
    pdf_mode: &str,
    max_image_pages: usize,
) -> (Vec<Value>, usize) {
    if pdf_mode == "passthrough" {
        return (vec![block.clone()], 0);
    }

    let src = match block.get("source") {
        Some(v) => v,
        None => return (vec![block.clone()], 0),
    };
    let src_type = src.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let media_type = src.get("media_type").and_then(|v| v.as_str()).unwrap_or("");
    if src_type != "base64" || media_type != "application/pdf" {
        return (vec![block.clone()], 0);
    }

    let title = block
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("attached.pdf");
    let b64_data = src.get("data").and_then(|v| v.as_str()).unwrap_or("");
    let pdf_bytes = match base64::engine::general_purpose::STANDARD.decode(b64_data) {
        Ok(b) => b,
        Err(e) => {
            return (
                vec![json!({
                    "type": "text",
                    "text": format!("[PDF 附件 {title} Base64 解码失败: {e}]")
                })],
                0,
            )
        }
    };

    // 1. Pure-Rust text extraction (zero external dependency, safe against panics)
    let rust_text = std::panic::catch_unwind(|| pdf_extract::extract_text_from_mem(&pdf_bytes))
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or_default()
        .trim()
        .to_string();

    // 2. If `text_and_images` mode, render up to `max_image_pages` pages via PyMuPDF if available
    let mut rendered_images: Vec<String> = Vec::new();
    let mut page_count: usize = 0;
    let mut pymupdf_text: Option<String> = None;

    if pdf_mode == "text_and_images" && max_image_pages > 0 {
        if let Some((pc, opt_txt, imgs)) = render_pdf_pages_via_pymupdf(&pdf_bytes, max_image_pages)
        {
            page_count = pc;
            pymupdf_text = opt_txt;
            rendered_images = imgs;
        }
    }

    let final_text = pymupdf_text
        .filter(|t| !t.trim().is_empty())
        .unwrap_or(rust_text);

    let mut out: Vec<Value> = Vec::new();
    let img_count = rendered_images.len();

    if !final_text.is_empty() {
        let header = if img_count > 0 {
            format!(
                "[Rust 网关已解析 PDF 附件：{title}（共 {page_count} 页），以下同时提供全文文本与前 {img_count} 页高清图像]\n\n"
            )
        } else {
            format!("[Rust 网关已提取 PDF 附件文本：{title}]\n\n")
        };
        out.push(json!({
            "type": "text",
            "text": format!("{header}{final_text}")
        }));
    } else if img_count > 0 {
        out.push(json!({
            "type": "text",
            "text": format!("[PDF 附件 {title} 为扫描件/无嵌入文本，已渲染前 {img_count} 页图像]")
        }));
    } else {
        out.push(json!({
            "type": "text",
            "text": format!("[PDF 附件 {title} 未提取到文本（可能是纯图片扫描件）]")
        }));
    }

    for img_b64 in rendered_images {
        out.push(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": "image/png",
                "data": img_b64
            }
        }));
    }

    (out, img_count)
}

fn render_pdf_pages_via_pymupdf(
    pdf_bytes: &[u8],
    max_pages: usize,
) -> Option<(usize, Option<String>, Vec<String>)> {
    let py_script = r#"
import sys, json, base64, fitz
max_pages = int(sys.argv[1])
data = sys.stdin.buffer.read()
doc = fitz.open(stream=data, filetype="pdf")
pc = len(doc)
texts = []
for i, page in enumerate(doc, 1):
    t = (page.get_text("text") or "").strip()
    if t:
        texts.append(f"--- 第 {i}/{pc} 页 ---\n{t}")
imgs = []
for i in range(min(pc, max_pages)):
    pix = doc[i].get_pixmap(dpi=150)
    imgs.append(base64.b64encode(pix.tobytes("png")).decode("ascii"))
doc.close()
print(json.dumps({"page_count": pc, "text": "\n\n".join(texts), "images": imgs}, ensure_ascii=False))
"#;

    let mut cmd = Command::new("python");
    cmd.args(["-c", py_script, &max_pages.to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(pdf_bytes).ok()?;
    }
    let output = child.wait_with_output().ok()?;
    if !output.status.success() {
        return None;
    }
    let v: Value = serde_json::from_slice(&output.stdout).ok()?;
    let pc = v.get("page_count")?.as_u64()? as usize;
    let txt = v.get("text").and_then(|x| x.as_str()).map(|s| s.to_string());
    let imgs = v
        .get("images")?
        .as_array()?
        .iter()
        .filter_map(|x| x.as_str().map(|s| s.to_string()))
        .collect::<Vec<_>>();
    Some((pc, txt, imgs))
}
