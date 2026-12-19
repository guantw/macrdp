use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;

use ironrdp_cliprdr::pdu::*;

use crate::file::read_file_range;

#[derive(Debug, Clone, Copy, PartialEq)]
enum RequestKind {
    Size,
    Data,
}

type StreamMapping = (u32, RequestKind);

const CHUNK_SIZE: u32 = 1024 * 1024;

struct IncomingFile {
    // Separate directories also preserve identically named files from different folders.
    directory: tempfile::TempDir,
    received: u64,
}

pub struct FileTransferManager {
    local_files: Vec<PathBuf>,
    incoming_descriptors: Vec<FileDescriptor>,
    incoming_files: HashMap<u32, IncomingFile>,
    published: Vec<tempfile::TempDir>,
    stream_to_index: HashMap<u32, StreamMapping>,
    unidentified_failures: usize,
    temp_dir: PathBuf,
    max_file_size: u64,
    locked: bool,
    next_stream_id: u32,
}

impl FileTransferManager {
    pub fn new(temp_dir: PathBuf, max_file_size: u64) -> Self {
        fs::create_dir_all(&temp_dir).ok();
        Self {
            local_files: Vec::new(),
            incoming_descriptors: Vec::new(),
            incoming_files: HashMap::new(),
            published: Vec::new(),
            stream_to_index: HashMap::new(),
            unidentified_failures: 0,
            temp_dir,
            max_file_size,
            locked: false,
            next_stream_id: 1,
        }
    }

    pub fn set_local_files(&mut self, paths: Vec<PathBuf>) {
        self.local_files = paths;
    }

    pub fn build_file_list(&mut self) -> PackedFileList {
        let mut files = Vec::new();
        // FileContentsRequest.index refers to the advertised list, including after filtering.
        self.local_files.retain(|path| {
            let (Ok(meta), Some(name)) = (fs::metadata(path), path.file_name()) else {
                return false;
            };
            if !meta.is_file() || meta.len() > self.max_file_size {
                return false;
            }
            files.push(FileDescriptor {
                name: name.to_string_lossy().into_owned(),
                file_size: Some(meta.len()),
                attributes: None,
                last_write_time: None,
            });
            true
        });
        PackedFileList { files }
    }

    pub fn handle_contents_request(
        &mut self,
        request: &FileContentsRequest,
    ) -> FileContentsResponse<'static> {
        let index = request.index;
        let stream_id = request.stream_id;

        let Some(path) = self.local_files.get(index as usize) else {
            tracing::warn!(index, stream_id, "CLIPRDR invalid Mac file index");
            return FileContentsResponse::new_error(stream_id);
        };

        if request.flags.contains(FileContentsFlags::SIZE) {
            match fs::metadata(path) {
                Ok(meta) => {
                    if meta.len() > self.max_file_size {
                        tracing::warn!(
                            index, stream_id,
                            size = meta.len(),
                            max = self.max_file_size,
                            "CLIPRDR Mac file exceeds size limit"
                        );
                        return FileContentsResponse::new_error(stream_id);
                    }
                    FileContentsResponse::new_size_response(stream_id, meta.len())
                }
                Err(e) => {
                    tracing::warn!(index, stream_id, error = %e, "CLIPRDR failed to read Mac file metadata");
                    FileContentsResponse::new_error(stream_id)
                }
            }
        } else if request.flags.contains(FileContentsFlags::DATA) {
            match read_file_range(path, request.position, request.requested_size, self.max_file_size)
            {
                Ok(data) => FileContentsResponse::new_data_response(stream_id, data),
                Err(e) => {
                    tracing::warn!(index, stream_id, error = %e, "CLIPRDR failed to read Mac file range");
                    FileContentsResponse::new_error(stream_id)
                }
            }
        } else {
            tracing::warn!(index, stream_id, "CLIPRDR unknown file contents request flags");
            FileContentsResponse::new_error(stream_id)
        }
    }

    pub fn set_incoming_descriptors(&mut self, descriptors: Vec<FileDescriptor>) {
        if !self.stream_to_index.is_empty() {
            tracing::warn!(pending = self.stream_to_index.len(), "CLIPRDR new copy interrupted incoming files");
        }
        self.incoming_files.clear();
        self.stream_to_index.clear();
        self.unidentified_failures = 0;
        self.incoming_descriptors = descriptors;
    }

    pub fn generate_contents_requests(&mut self) -> Vec<FileContentsRequest> {
        (0..self.incoming_descriptors.len())
            .filter_map(|index| self.next_request(index as u32))
            .collect()
    }

    fn next_request(&mut self, index: u32) -> Option<FileContentsRequest> {
        let desc = &self.incoming_descriptors[index as usize];
        let (kind, flags, position, requested_size) = match desc.file_size {
            None => (RequestKind::Size, FileContentsFlags::SIZE, 0, 8),
            Some(size) if size > self.max_file_size => {
                tracing::warn!(index, size, max = self.max_file_size, "CLIPRDR incoming file exceeds size limit");
                return None;
            }
            Some(size) => {
                if let std::collections::hash_map::Entry::Vacant(slot) = self.incoming_files.entry(index) {
                    if desc.name.contains(['/', '\\']) || matches!(desc.name.as_str(), "" | "." | "..") {
                        tracing::warn!(index, "CLIPRDR rejected invalid file name");
                        return None;
                    }
                    let directory = tempfile::Builder::new().prefix("file-").tempdir_in(&self.temp_dir)
                        .and_then(|dir| {
                            fs::File::create(dir.path().join(&desc.name))?;
                            Ok(dir)
                        });
                    let directory = match directory {
                        Ok(directory) => directory,
                        Err(error) => {
                            tracing::warn!(kind = ?error.kind(), index, "CLIPRDR failed to create incoming file");
                            return None;
                        }
                    };
                    slot.insert(IncomingFile { directory, received: 0 });
                    tracing::info!(target: "clipboard_files", index, size, "CLIPRDR created incoming file");
                }
                let position = self.incoming_files[&index].received;
                if position == size {
                    return None;
                }
                let remaining = (size - position).min(u64::from(CHUNK_SIZE));
                (RequestKind::Data, FileContentsFlags::DATA, position, remaining as u32)
            }
        };
        let stream_id = self.next_stream_id;
        self.next_stream_id = self.next_stream_id.wrapping_add(1);
        self.stream_to_index.insert(stream_id, (index, kind));
        tracing::info!(target: "clipboard_files", stream = stream_id, index, ?kind, offset = position,
            bytes = requested_size, "CLIPRDR prepared file contents request");
        Some(FileContentsRequest {
            stream_id, index, flags, position, requested_size, data_id: None,
        })
    }

    pub fn handle_contents_response(
        &mut self,
        response: &FileContentsResponse<'_>,
    ) -> Option<FileContentsRequest> {
        let stream = response.stream_id();
        let bytes = response.data().len();
        // An empty CB_RESPONSE_FAIL from Windows can carry -1 instead of the
        // request ID. Count it without guessing which parallel file failed.
        if response == &FileContentsResponse::new_error(stream) {
            tracing::warn!(stream, "CLIPRDR client rejected file contents request");
            if stream == u32::MAX && self.has_pending_requests() {
                self.unidentified_failures += 1;
                return None;
            }
        }
        let Some((index, kind)) = self.stream_to_index.remove(&stream) else {
            tracing::warn!(stream, bytes, "CLIPRDR unmatched file contents response");
            return None;
        };
        let desc = &mut self.incoming_descriptors[index as usize];
        match kind {
            RequestKind::Size => {
                let Ok(size) = response.data_as_size() else {
                    tracing::warn!(stream, index, bytes, "CLIPRDR invalid file size response");
                    return None;
                };
                tracing::info!(target: "clipboard_files", stream, index, size, "CLIPRDR received file size");
                desc.file_size = Some(size);
            }
            RequestKind::Data => {
                let file = self.incoming_files.get_mut(&index)?;
                let data = response.data();
                if data.is_empty() || data.len() > CHUNK_SIZE as usize
                    || data.len() as u64 > desc.file_size? - file.received
                {
                    self.incoming_files.remove(&index);
                    tracing::warn!(stream, index, bytes, "CLIPRDR empty or oversized file contents response");
                    return None;
                }
                // Only one outstanding range per file. Close the descriptor between chunks
                // so a large selection does not require one open handle per copied file.
                let path = file.directory.path().join(&desc.name);
                if let Err(error) = fs::OpenOptions::new().append(true).open(path)
                    .and_then(|mut output| output.write_all(data))
                {
                    self.incoming_files.remove(&index);
                    tracing::warn!(%error, stream, index, bytes, "CLIPRDR failed to write incoming file");
                    return None;
                }
                file.received += data.len() as u64;
                tracing::info!(target: "clipboard_files", stream, index, bytes, received = file.received,
                    total = desc.file_size, "CLIPRDR wrote file contents response");
            }
        }
        self.next_request(index)
    }

    pub(crate) fn has_pending_requests(&self) -> bool {
        self.stream_to_index.len() > self.unidentified_failures
    }

    pub fn all_incoming_complete(&self) -> bool {
        !self.incoming_descriptors.is_empty() && !self.has_pending_requests()
    }

    pub fn flush_incoming_files(&mut self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        for (index, desc) in self.incoming_descriptors.drain(..).enumerate() {
            if let Some(file) = self.incoming_files.remove(&(index as u32)) {
                if Some(file.received) == desc.file_size {
                    paths.push(file.directory.path().join(desc.name));
                    self.published.push(file.directory);
                }
            }
        }
        self.stream_to_index.clear();
        self.unidentified_failures = 0;
        paths
    }

    pub fn lock(&mut self) {
        self.locked = true;
    }

    pub fn unlock(&mut self) {
        self.locked = false;
    }

    pub fn clear(&mut self) {
        self.local_files.clear();
        self.incoming_descriptors.clear();
        self.incoming_files.clear();
        self.stream_to_index.clear();
        self.unidentified_failures = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "macrdp-transfer-test-{}-{}",
            std::process::id(),
            name,
        ));
        fs::create_dir_all(&dir).ok();
        dir
    }

    #[test]
    fn handle_size_request() {
        let dir = temp_dir("size");
        let file_path = dir.join("test.txt");
        fs::write(&file_path, b"hello world").unwrap();

        let mut mgr = FileTransferManager::new(dir.clone(), 1024 * 1024);
        mgr.set_local_files(vec![file_path]);

        let request = FileContentsRequest {
            stream_id: 1,
            index: 0,
            flags: FileContentsFlags::SIZE,
            position: 0,
            requested_size: 8,
            data_id: None,
        };

        let response = mgr.handle_contents_request(&request);
        assert_eq!(response.stream_id(), 1);
        let size = response.data_as_size().unwrap();
        assert_eq!(size, 11);

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn handle_data_request() {
        let dir = temp_dir("data");
        let file_path = dir.join("data.bin");
        fs::write(&file_path, b"ABCDEF").unwrap();

        let mut mgr = FileTransferManager::new(dir.clone(), 1024 * 1024);
        mgr.set_local_files(vec![file_path]);

        let request = FileContentsRequest {
            stream_id: 2,
            index: 0,
            flags: FileContentsFlags::DATA,
            position: 2,
            requested_size: 3,
            data_id: None,
        };

        let response = mgr.handle_contents_request(&request);
        assert_eq!(response.data(), b"CDE");

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn size_limit_enforcement() {
        let dir = temp_dir("limit");
        let file_path = dir.join("big.bin");
        fs::write(&file_path, vec![0u8; 200]).unwrap();

        let mut mgr = FileTransferManager::new(dir.clone(), 100);
        mgr.set_local_files(vec![file_path]);

        let request = FileContentsRequest {
            stream_id: 3,
            index: 0,
            flags: FileContentsFlags::SIZE,
            position: 0,
            requested_size: 8,
            data_id: None,
        };

        let response = mgr.handle_contents_request(&request);
        assert!(response.data().is_empty());

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn generate_and_handle_incoming() {
        let dir = temp_dir("incoming");
        let mut mgr = FileTransferManager::new(dir.clone(), 1024 * 1024);

        let descriptor = |name: &str, file_size| FileDescriptor {
            name: name.into(), file_size, attributes: None, last_write_time: None,
        };
        mgr.set_incoming_descriptors(vec![
            descriptor("a.txt", Some(5)),
            descriptor("b.txt", None),
            descriptor("empty", Some(0)),
            descriptor("large", Some(1024 * 1024 + 1)),
            descriptor("rejected", Some(398)),
        ]);
        let requests = mgr.generate_contents_requests();
        assert_eq!(requests.len(), 3);
        // The failed file is only identifiable after the other two streams respond.
        mgr.handle_contents_response(&FileContentsResponse::new_error(u32::MAX));
        let rest = mgr.handle_contents_response(&FileContentsResponse::new_data_response(
            requests[0].stream_id, b"hel".to_vec(),
        )).unwrap();
        assert_eq!((rest.position, rest.requested_size), (3, 2));
        let partial = mgr.incoming_files[&0].directory.path().join("a.txt");
        assert_eq!(fs::read(&partial).unwrap(), b"hel");
        let second = mgr.handle_contents_response(&FileContentsResponse::new_size_response(
            requests[1].stream_id, 3,
        )).unwrap();
        assert_eq!((second.index, second.requested_size), (1, 3));
        mgr.handle_contents_response(&FileContentsResponse::new_data_response(
            second.stream_id, b"bye".to_vec(),
        ));
        assert!(!mgr.all_incoming_complete());
        mgr.handle_contents_response(&FileContentsResponse::new_data_response(
            rest.stream_id, b"lo".to_vec(),
        ));
        assert!(mgr.all_incoming_complete());

        let paths = mgr.flush_incoming_files();
        assert_eq!(paths.len(), 3);
        assert_eq!(fs::read_to_string(&paths[0]).unwrap(), "hello");
        assert_eq!(fs::read_to_string(&paths[1]).unwrap(), "bye");
        assert_eq!(fs::metadata(&paths[2]).unwrap().len(), 0);
        let unrelated = dir.join("a.txt");
        fs::write(&unrelated, "existing").unwrap();
        drop(mgr);
        assert!(!paths[0].exists());
        assert_eq!(fs::read_to_string(unrelated).unwrap(), "existing");

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn incoming_ranges_are_bounded_and_interrupted_copies_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let size = u64::from(CHUNK_SIZE) + 2;
        let mut mgr = FileTransferManager::new(dir.path().to_owned(), size);
        mgr.set_incoming_descriptors(vec![FileDescriptor {
            name: "large.txt".into(), file_size: Some(size), attributes: None, last_write_time: None,
        }]);
        let request = mgr.generate_contents_requests().remove(0);
        assert_eq!(request.requested_size, CHUNK_SIZE);
        let next = mgr.handle_contents_response(&FileContentsResponse::new_data_response(
            request.stream_id, vec![1; CHUNK_SIZE as usize],
        )).unwrap();
        assert_eq!((next.position, next.requested_size), (u64::from(CHUNK_SIZE), 2));
        mgr.set_incoming_descriptors(Vec::new());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn unlock_clears_state() {
        let dir = temp_dir("unlock");
        let mut mgr = FileTransferManager::new(dir.clone(), 1024 * 1024);

        mgr.set_local_files(vec![PathBuf::from("/tmp/fake")]);
        mgr.lock();
        assert!(mgr.locked);
        mgr.unlock();
        assert!(!mgr.locked);
        assert!(mgr.incoming_files.is_empty());

        fs::remove_dir_all(&dir).ok();
    }
}
