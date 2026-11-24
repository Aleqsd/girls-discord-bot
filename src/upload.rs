//! OpenAI multipart bodies (design §9.4): `FormData` + `Blob` from a buffer already in JS memory, or a
//! **streamed** body: the CDN response piped into a `FixedLengthStream` between a multipart prefix and
//! suffix, so a 25 MiB upload never sits in wasm memory.

use girls_core::openai::{
    multipart_boundary, multipart_content_type, multipart_len, multipart_prefix, multipart_suffix,
    transcription_language_field,
};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;

use crate::time;

/// `FormData` with `model`, the locale field and `file` (the runtime sets the multipart boundary).
pub fn form_from_buffer(
    data: &js_sys::ArrayBuffer,
    filename: &str,
    mime: &str,
    model: &str,
    locale: Option<&str>,
) -> Result<web_sys::FormData, JsValue> {
    let parts = js_sys::Array::of1(data);
    let opts = web_sys::BlobPropertyBag::new();
    opts.set_type(mime);
    let blob = web_sys::Blob::new_with_buffer_source_sequence_and_options(&parts, &opts)?;
    let form = web_sys::FormData::new()?;
    form.append_with_str("model", model)?;
    if let Some(locale) = locale {
        form.append_with_str(transcription_language_field(model), locale)?;
    }
    form.append_with_blob_and_filename("file", &blob, filename)?;
    Ok(form)
}

/// A streamed multipart body: `readable` goes to `fetch`, [`StreamedBody::feed`] fills `writable`.
pub struct StreamedBody {
    pub readable: web_sys::ReadableStream,
    pub content_type: String,
    pub length: u64,
    writable: web_sys::WritableStream,
    prefix: String,
    suffix: String,
}

impl StreamedBody {
    /// Frames a file of exactly `file_len` bytes.
    pub fn new(
        model: &str,
        locale: Option<&str>,
        filename: &str,
        mime: &str,
        file_len: u64,
    ) -> Result<Self, JsValue> {
        let boundary = multipart_boundary(time::random_u128());
        let prefix = multipart_prefix(&boundary, model, locale, filename, mime);
        let suffix = multipart_suffix(&boundary);
        let length = multipart_len(&prefix, file_len, &suffix);
        let fixed = match u32::try_from(length) {
            Ok(len) => worker::worker_sys::FixedLengthStream::new(len)?,
            Err(_) => {
                worker::worker_sys::FixedLengthStream::new_big_int(js_sys::BigInt::from(length))?
            }
        };
        let stream: &web_sys::TransformStream = fixed.unchecked_ref();
        Ok(Self {
            readable: stream.readable(),
            content_type: multipart_content_type(&boundary),
            length,
            writable: stream.writable(),
            prefix,
            suffix,
        })
    }

    /// Writes the prefix, pipes `file` (the CDN body) without closing, writes the suffix and closes.
    /// The upload `fetch` must already be running: writes wait until the request consumes the
    /// readable side.
    pub async fn feed(&self, file: web_sys::ReadableStream) -> Result<(), JsValue> {
        write_all(&self.writable, self.prefix.as_bytes()).await?;
        let opts = web_sys::StreamPipeOptions::new();
        opts.set_prevent_close(true);
        JsFuture::from(file.pipe_to_with_options(&self.writable, &opts)).await?;
        write_all(&self.writable, self.suffix.as_bytes()).await?;
        let writer = self.writable.get_writer()?;
        JsFuture::from(writer.close()).await?;
        Ok(())
    }

    /// Aborts the body after a failure (the upload then fails instead of hanging).
    pub fn abort(&self) {
        let _ = self.writable.abort();
    }
}

async fn write_all(writable: &web_sys::WritableStream, bytes: &[u8]) -> Result<(), JsValue> {
    let writer = writable.get_writer()?;
    let chunk = js_sys::Uint8Array::from(bytes);
    let result = JsFuture::from(writer.write_with_chunk(&chunk)).await;
    writer.release_lock();
    result.map(|_| ())
}
