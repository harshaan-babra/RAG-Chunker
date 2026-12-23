-- The extension picks the converter, so the same bytes as .txt and as .md give different
-- output: key stored conversions by bytes and extension, not bytes alone.
ALTER TABLE documents ADD COLUMN ext TEXT;
-- Same rule as convert::extension. Stored rows always have one, since files without an
-- extension are rejected; '' only guards the NOT NULL below.
UPDATE documents SET ext = COALESCE(lower(substring(filename FROM '\.([^./]+)$')), '');
ALTER TABLE documents ALTER COLUMN ext SET NOT NULL;

DROP INDEX documents_sha256_key;
CREATE UNIQUE INDEX documents_sha256_ext_key ON documents (sha256, ext);
