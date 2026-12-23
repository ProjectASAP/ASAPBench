use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

pub const DEFAULT_READ_BUFFER_BYTES: usize = 8 << 20;

#[derive(Debug, Clone, PartialEq)]
pub struct SeriesLine {
    pub line: u64,
    pub labels: BTreeMap<String, String>,
    pub points: Vec<(i64, f64)>,
    pub null_values: u64,
    pub empty_labels: u64,
}

#[derive(Deserialize)]
struct Line {
    metric: BTreeMap<String, String>,
    values: Vec<Option<f64>>,
    timestamps: Vec<i64>,
}

pub type ByteObserver = Box<dyn FnMut(&[u8]) + Send>;

struct Observed<R> {
    inner: R,
    observe: ByteObserver,
}

impl<R: Read> Read for Observed<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let count = self.inner.read(buffer)?;
        (self.observe)(&buffer[..count]);
        Ok(count)
    }
}

pub struct JsonLinesReader {
    path: PathBuf,
    input: Box<dyn BufRead + Send>,
    buffer: Vec<u8>,
    line: u64,
}

impl JsonLinesReader {
    pub fn open(path: &Path) -> Result<JsonLinesReader> {
        JsonLinesReader::open_observed(path, DEFAULT_READ_BUFFER_BYTES, Box::new(|_| {}))
    }

    pub fn open_observed(
        path: &Path,
        read_buffer_bytes: usize,
        observe: ByteObserver,
    ) -> Result<JsonLinesReader> {
        let file = Observed {
            inner: File::open(path).with_context(|| format!("opening {}", path.display()))?,
            observe,
        };
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let input: Box<dyn BufRead + Send> = if name.ends_with(".gz") {
            Box::new(BufReader::with_capacity(
                read_buffer_bytes,
                flate2::read::MultiGzDecoder::new(BufReader::new(file)),
            ))
        } else if name.ends_with(".zst") {
            Box::new(BufReader::with_capacity(
                read_buffer_bytes,
                zstd::stream::read::Decoder::new(file)
                    .with_context(|| format!("opening {} as zstd", path.display()))?,
            ))
        } else {
            Box::new(BufReader::with_capacity(read_buffer_bytes, file))
        };
        Ok(JsonLinesReader {
            path: path.to_path_buf(),
            input,
            buffer: Vec::new(),
            line: 0,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn parse(&self, text: &[u8]) -> Result<SeriesLine> {
        let parsed: Line = serde_json::from_slice(text).with_context(|| {
            format!(
                "{} line {}: not a series line",
                self.path.display(),
                self.line
            )
        })?;
        if parsed.values.len() != parsed.timestamps.len() {
            bail!(
                "{} line {}: {} values but {} timestamps",
                self.path.display(),
                self.line,
                parsed.values.len(),
                parsed.timestamps.len()
            );
        }
        if let Some(at) = parsed
            .timestamps
            .windows(2)
            .position(|pair| pair[1] <= pair[0])
        {
            bail!(
                "{} line {}: timestamp {} at position {} does not increase on {}",
                self.path.display(),
                self.line,
                parsed.timestamps[at + 1],
                at + 1,
                parsed.timestamps[at]
            );
        }
        let mut labels = parsed.metric;
        let before = labels.len();
        labels.retain(|_, value| !value.is_empty());
        let empty_labels = (before - labels.len()) as u64;
        if !labels.contains_key("__name__") {
            bail!(
                "{} line {}: the series has no __name__",
                self.path.display(),
                self.line
            );
        }
        let mut null_values = 0;
        let mut points = Vec::with_capacity(parsed.values.len());
        for (value, ts) in parsed.values.into_iter().zip(parsed.timestamps) {
            match value {
                Some(value) => points.push((ts, value)),
                None => null_values += 1,
            }
        }
        Ok(SeriesLine {
            line: self.line,
            labels,
            points,
            null_values,
            empty_labels,
        })
    }
}

impl Iterator for JsonLinesReader {
    type Item = Result<SeriesLine>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            self.buffer.clear();
            match self.input.read_until(b'\n', &mut self.buffer) {
                Ok(0) => return None,
                Ok(_) => {}
                Err(error) => {
                    return Some(Err(anyhow::Error::new(error).context(format!(
                        "reading {} after line {}",
                        self.path.display(),
                        self.line
                    ))))
                }
            }
            self.line += 1;
            let text = self.buffer.trim_ascii();
            if text.is_empty() {
                continue;
            }
            return Some(self.parse(text));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn read_all(path: &Path) -> Result<Vec<SeriesLine>> {
        JsonLinesReader::open(path)?.collect()
    }

    fn written(directory: &Path, name: &str, text: &str) -> PathBuf {
        let path = directory.join(name);
        let bytes = text.as_bytes();
        let mut file = File::create(&path).unwrap();
        if name.ends_with(".gz") {
            let mut encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
            encoder.write_all(bytes).unwrap();
            encoder.finish().unwrap();
        } else if name.ends_with(".zst") {
            file.write_all(&zstd::encode_all(bytes, 1).unwrap())
                .unwrap();
        } else {
            file.write_all(bytes).unwrap();
        }
        path
    }

    fn scratch(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("vm-json-lines-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    const TWO_SERIES: &str = concat!(
        r#"{"metric":{"__name__":"up","job":"node"},"values":[1,0.5,null],"timestamps":[1000,2000,3000]}"#,
        "\n",
        "\n",
        r#"{"timestamps":[1500],"values":[7],"metric":{"instance":"","__name__":"temp","site":"sé\"1"}}"#,
        "\r\n"
    );

    #[test]
    fn reads_any_key_order_drops_nulls_and_empty_labels() {
        let directory = scratch("order");
        let lines = read_all(&written(&directory, "a.jsonl", TWO_SERIES)).unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].line, 1);
        assert_eq!(lines[0].points, vec![(1000, 1.0), (2000, 0.5)]);
        assert_eq!(lines[0].null_values, 1);
        assert_eq!(lines[1].line, 3);
        assert_eq!(lines[1].empty_labels, 1);
        assert_eq!(
            lines[1].labels,
            BTreeMap::from([
                ("__name__".to_string(), "temp".to_string()),
                ("site".to_string(), "sé\"1".to_string()),
            ])
        );
    }

    #[test]
    fn reads_gzip_and_zstd_alike() {
        let directory = scratch("compressed");
        let plain = read_all(&written(&directory, "a.jsonl", TWO_SERIES)).unwrap();
        assert_eq!(
            read_all(&written(&directory, "a.jsonl.gz", TWO_SERIES)).unwrap(),
            plain
        );
        assert_eq!(
            read_all(&written(&directory, "a.jsonl.zst", TWO_SERIES)).unwrap(),
            plain
        );
    }

    #[test]
    fn observes_every_raw_byte() {
        let directory = scratch("observed");
        let path = written(&directory, "a.jsonl.gz", TWO_SERIES);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(0u64));
        let counter = std::sync::Arc::clone(&seen);
        let reader = JsonLinesReader::open_observed(
            &path,
            DEFAULT_READ_BUFFER_BYTES,
            Box::new(move |bytes| *counter.lock().unwrap() += bytes.len() as u64),
        )
        .unwrap();
        assert_eq!(reader.count(), 2);
        assert_eq!(
            *seen.lock().unwrap(),
            std::fs::metadata(&path).unwrap().len()
        );
    }

    #[test]
    fn refuses_timestamps_that_do_not_increase() {
        let directory = scratch("order-check");
        let text = r#"{"metric":{"__name__":"m"},"values":[1,2],"timestamps":[5,5]}"#;
        let error = read_all(&written(&directory, "a.jsonl", text)).unwrap_err();
        assert!(format!("{error:#}").contains("line 1"), "{error:#}");
    }

    #[test]
    fn refuses_unequal_lengths_and_missing_names() {
        let directory = scratch("shape-check");
        let lengths = r#"{"metric":{"__name__":"m"},"values":[1,2],"timestamps":[5]}"#;
        assert!(read_all(&written(&directory, "a.jsonl", lengths)).is_err());
        let nameless = r#"{"metric":{"job":"x"},"values":[1],"timestamps":[5]}"#;
        assert!(read_all(&written(&directory, "b.jsonl", nameless)).is_err());
    }
}
