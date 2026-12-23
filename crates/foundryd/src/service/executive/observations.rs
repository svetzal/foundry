//! Replay observation facts written while the live subscriber was behind or restarting.
use super::FoundryService;
use foundry_sdk::event::{Event, EventType};
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, ErrorKind, Seek, SeekFrom},
    path::{Path, PathBuf},
};
use tonic::Status;

type Offsets = BTreeMap<String, u64>;

fn internal(e: impl std::fmt::Display) -> Status {
    Status::internal(e.to_string())
}

fn read_batch(dir: &Path, offsets: &mut Offsets, first_start: bool) -> Result<Vec<Event>, Status> {
    let files = match foundry_sdk::files::read_dir(dir) {
        Ok(files) => files,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(internal(e)),
    };
    let mut paths = files
        .map(|f| f.map(|e| e.path()))
        .collect::<Result<Vec<PathBuf>, _>>()
        .map_err(internal)?;
    paths.sort();
    let mut observations = vec![];
    for path in paths {
        let Some(name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| n.len() == 13 && path.extension().is_some_and(|ext| ext == "jsonl"))
        else {
            continue;
        };
        let file = foundry_sdk::files::open(&path).map_err(internal)?;
        let size = foundry_sdk::files::metadata(&path).map_err(internal)?.len();
        let offset = offsets.entry(name.to_owned()).or_default();
        if first_start {
            *offset = size;
            continue;
        }
        if *offset == size {
            continue;
        }
        if *offset > size {
            *offset = 0;
        }
        let mut reader = BufReader::new(file);
        reader.seek(SeekFrom::Start(*offset)).map_err(internal)?;
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line).map_err(internal)?;
            if !line.ends_with('\n') {
                break;
            }
            *offset += n as u64;
            // The daemon writes compact JSONL. Decode full events only for the observer.
            if line.contains("\"event_type\":\"ops_observed\"")
                || line.contains("\"event_type\":\"work_reconcile_completed\"")
            {
                let event: Event = serde_json::from_str(&line).map_err(internal)?;
                if matches!(
                    event.event_type,
                    EventType::OpsObserved | EventType::WorkReconcileCompleted
                ) {
                    observations.push(event);
                }
            }
            if observations.len() >= 32 {
                return Ok(observations);
            }
        }
    }
    Ok(observations)
}

impl FoundryService {
    pub(super) async fn replay_observations(&self) -> Result<(), Status> {
        let path = self.work_items_path.with_file_name("executive-observations.json");
        let old = match foundry_sdk::files::nonblocking::read(&path).await {
            Ok(bytes) => Some(serde_json::from_slice::<Offsets>(&bytes).map_err(internal)?),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(internal(e)),
        };
        let first = old.is_none();
        let mut offsets = old.clone().unwrap_or_default();
        let dir = self.events_dir.clone();
        let (offsets, facts) = tokio::task::spawn_blocking(move || {
            let facts = read_batch(&dir, &mut offsets, first)?;
            Ok::<_, Status>((offsets, facts))
        })
        .await
        .map_err(internal)??;
        if old.as_ref() == Some(&offsets) {
            return Ok(());
        }
        for event in facts {
            self.observe_executive_event(&event).await?;
        }
        let tmp = path.with_extension("json.tmp");
        if let Some(parent) = path.parent() {
            foundry_sdk::files::nonblocking::create_dir_all(parent)
                .await
                .map_err(internal)?;
        }
        foundry_sdk::files::nonblocking::write(
            &tmp,
            serde_json::to_vec(&offsets).map_err(internal)?,
        )
        .await
        .map_err(internal)?;
        foundry_sdk::files::nonblocking::rename(tmp, path).await.map_err(internal)
    }
}
