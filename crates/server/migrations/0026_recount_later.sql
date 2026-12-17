-- Where a device's credit still has to be counted again from: frame edits that reached further back than its rewind
-- allowance let the upload count right away. The background job counts it and clears this.
ALTER TABLE devices ADD COLUMN recount_from DOUBLE PRECISION;
