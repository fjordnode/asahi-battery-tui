use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::Path;

pub fn prune(path: &Path, cutoff: u64) -> io::Result<()> {
    let input = match File::open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    let tmp = path.with_extension(format!("csv.{}.tmp", std::process::id()));
    let mut output = BufWriter::new(File::create_new(&tmp)?);
    let result = (|| {
        for line in BufReader::new(input).lines() {
            let line = line?;
            let timestamp = line.split(',').next().and_then(|ts| ts.parse::<u64>().ok());
            // Preserve unfamiliar records instead of silently discarding them.
            if !matches!(timestamp, Some(ts) if ts < cutoff) {
                writeln!(output, "{line}")?;
            }
        }
        output.flush()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failed_read_leaves_original_intact() {
        let path = std::env::temp_dir().join(format!("battery-log-{}.csv", std::process::id()));
        let original = b"1,old\n2,\xff\n3,keep\n";
        let mut file = File::create_new(&path).unwrap();
        file.write_all(original).unwrap();
        assert!(prune(&path, 3).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        fs::write(&path, "1,old\n3,keep\n").unwrap();
        prune(&path, 3).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "3,keep\n");
        fs::remove_file(path).unwrap();
    }
}
