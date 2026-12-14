//! Deliberately small fixed-layout binary encoding; not an external RPC protocol.
use crate::*;

const DOMAIN: &[u8] = b"converge.continuum/change\0";

pub(crate) struct Writer(pub(crate) Vec<u8>);
impl Writer {
    pub(crate) fn raw(&mut self, bytes: &[u8]) -> Result<(), Error> {
        if bytes.len() > MAX_WIRE_BYTES.saturating_sub(self.0.len()) {
            return Err(Error::LimitExceeded);
        }
        self.0.extend_from_slice(bytes);
        Ok(())
    }
    pub(crate) fn byte(&mut self, byte: u8) -> Result<(), Error> {
        self.raw(&[byte])
    }
    pub(crate) fn count(&mut self, count: usize) -> Result<(), Error> {
        self.raw(
            &u32::try_from(count)
                .map_err(|_| Error::LimitExceeded)?
                .to_be_bytes(),
        )
    }
    pub(crate) fn field(&mut self, bytes: &[u8]) -> Result<(), Error> {
        if bytes.len() > MAX_FIELD_BYTES {
            return Err(Error::LimitExceeded);
        }
        self.count(bytes.len())?;
        self.raw(bytes)
    }
    fn object(&mut self, object: &GitObjectId) -> Result<(), Error> {
        self.byte(object.format())?;
        self.raw(object.as_bytes())
    }
    pub(crate) fn change(&mut self, id: &ChangeId) -> Result<(), Error> {
        self.raw(&id.schema_version().to_be_bytes())?;
        self.byte(id.hash_algorithm())?;
        self.raw(id.digest())
    }
    fn state(&mut self, state: &Option<FileState>) -> Result<(), Error> {
        match state {
            None => self.byte(0),
            Some(state) => {
                self.byte(1)?;
                self.byte(state.mode as u8)?;
                self.object(&state.object)
            }
        }
    }
}

pub(super) fn encode(manifest: &Manifest) -> Result<Vec<u8>, Error> {
    let mut w = Writer(Vec::new());
    w.raw(DOMAIN)?;
    w.raw(&SCHEMA_VERSION.to_be_bytes())?;
    w.byte(HASH_SHA256)?;
    w.field(manifest.base.repository.as_bytes())?;
    w.object(&manifest.base.revision)?;
    w.object(&manifest.base.tree)?;
    w.count(manifest.modifications.len())?;
    for modification in &manifest.modifications {
        w.field(modification.path.as_bytes())?;
        w.state(&modification.before)?;
        w.state(&modification.after)?;
    }
    w.count(manifest.parents.len())?;
    for parent in &manifest.parents {
        w.change(parent)?;
    }
    w.count(manifest.dependencies.len())?;
    for dependency in &manifest.dependencies {
        w.change(&dependency.change)?;
        w.byte(dependency.kind as u8)?;
    }
    w.field(manifest.provenance.actor.as_bytes())?;
    w.count(manifest.provenance.work_items.len())?;
    for item in &manifest.provenance.work_items {
        w.field(item.as_bytes())?;
    }
    Ok(w.0)
}

pub(crate) struct Reader<'a>(pub(crate) &'a [u8]);
impl<'a> Reader<'a> {
    pub(crate) fn raw(&mut self, len: usize) -> Result<&'a [u8], Error> {
        let result = self.0.get(..len).ok_or(Error::Truncated)?;
        self.0 = &self.0[len..];
        Ok(result)
    }
    pub(crate) fn byte(&mut self) -> Result<u8, Error> {
        Ok(self.raw(1)?[0])
    }
    pub(crate) fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_be_bytes(
            self.raw(2)?.try_into().map_err(|_| Error::Truncated)?,
        ))
    }
    fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_be_bytes(
            self.raw(4)?.try_into().map_err(|_| Error::Truncated)?,
        ))
    }
    pub(crate) fn count(&mut self) -> Result<usize, Error> {
        let count = usize::try_from(self.u32()?).map_err(|_| Error::LimitExceeded)?;
        if count > MAX_ITEMS {
            return Err(Error::LimitExceeded);
        }
        Ok(count)
    }
    fn field(&mut self) -> Result<&'a [u8], Error> {
        let len = usize::try_from(self.u32()?).map_err(|_| Error::LimitExceeded)?;
        if len > MAX_FIELD_BYTES {
            return Err(Error::LimitExceeded);
        }
        self.raw(len)
    }
    pub(crate) fn text(&mut self) -> Result<String, Error> {
        let text = std::str::from_utf8(self.field()?).map_err(|_| Error::InvalidText)?;
        validate_text(text)?;
        Ok(text.to_owned())
    }
    fn object(&mut self) -> Result<GitObjectId, Error> {
        match self.byte()? {
            1 => Ok(GitObjectId::Sha1(
                self.raw(20)?.try_into().map_err(|_| Error::Truncated)?,
            )),
            2 => Ok(GitObjectId::Sha256(
                self.raw(32)?.try_into().map_err(|_| Error::Truncated)?,
            )),
            other => Err(Error::UnsupportedHash(other)),
        }
    }
    pub(crate) fn change(&mut self) -> Result<ChangeId, Error> {
        let schema = self.u16()?;
        let hash = self.byte()?;
        let digest = self.raw(32)?.try_into().map_err(|_| Error::Truncated)?;
        ChangeId::from_parts(schema, hash, digest)
    }
    fn state(&mut self) -> Result<Option<FileState>, Error> {
        match self.byte()? {
            0 => Ok(None),
            1 => {
                let mode = match self.byte()? {
                    1 => FileMode::Regular,
                    2 => FileMode::Executable,
                    3 => FileMode::Symlink,
                    4 => FileMode::Gitlink,
                    other => return Err(Error::InvalidTag(other)),
                };
                Ok(Some(FileState {
                    mode,
                    object: self.object()?,
                }))
            }
            other => Err(Error::InvalidTag(other)),
        }
    }
}

pub(super) fn decode(bytes: &[u8]) -> Result<WorkingChange, Error> {
    if bytes.len() > MAX_WIRE_BYTES {
        return Err(Error::LimitExceeded);
    }
    let mut r = Reader(bytes);
    if r.raw(DOMAIN.len())? != DOMAIN {
        return Err(Error::NonCanonical);
    }
    let schema = r.u16()?;
    if schema != SCHEMA_VERSION {
        return Err(Error::UnsupportedSchema(schema));
    }
    let hash = r.byte()?;
    if hash != HASH_SHA256 {
        return Err(Error::UnsupportedHash(hash));
    }
    let base = GitBase {
        repository: r.text()?,
        revision: r.object()?,
        tree: r.object()?,
    };
    let mut modifications = Vec::new();
    for _ in 0..r.count()? {
        modifications.push(Modification {
            path: GitPath::new(r.field()?.to_vec())?,
            before: r.state()?,
            after: r.state()?,
        });
    }
    let mut parents = Vec::new();
    for _ in 0..r.count()? {
        parents.push(r.change()?);
    }
    let mut dependencies = Vec::new();
    for _ in 0..r.count()? {
        let change = r.change()?;
        let kind = match r.byte()? {
            1 => DependencyKind::Required,
            2 => DependencyKind::Optional,
            other => return Err(Error::InvalidTag(other)),
        };
        dependencies.push(Dependency { change, kind });
    }
    let actor = r.text()?;
    let mut work_items = Vec::new();
    for _ in 0..r.count()? {
        work_items.push(r.text()?);
    }
    if !r.0.is_empty() {
        return Err(Error::TrailingBytes);
    }
    Ok(WorkingChange {
        base,
        modifications,
        parents,
        dependencies,
        provenance: Provenance { actor, work_items },
        annotations: Annotations::default(),
    })
}
