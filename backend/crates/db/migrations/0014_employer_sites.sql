-- Employers' own websites, and the hiring platform their careers site runs
-- on (`core::jobs::employer_sites`). Sites come from a benchmark list of US
-- employers (Wikidata: 1,000+ employees) and from companies we only know
-- through job boards. A site on a platform we read becomes a discovery
-- candidate; the rest are counted, so the coverage report shows which
-- platform to support next.

-- A company's website, from Wikidata.
ALTER TABLE companies ADD COLUMN website text;

CREATE TABLE employer_sites (
    id            bigserial PRIMARY KEY,
    host          text NOT NULL UNIQUE,            -- the website's host, without www.
    website       text NOT NULL,
    name          text NOT NULL,
    source        text NOT NULL,                   -- benchmark | board | manual
    wikidata_id   text,
    employees     integer,
    -- The board-only company this site belongs to, if any.
    company_id    uuid REFERENCES companies (id) ON DELETE SET NULL,
    status        text NOT NULL DEFAULT 'pending', -- pending | found | none | blocked | error
    careers_url   text,
    -- What the careers site runs on: a platform we read ("workday"), one we
    -- don't yet ("icims", "eightfold"), or "jobposting" (schema.org data only).
    platform      text,
    token         text,
    supported     boolean,
    checked_at    timestamptz,
    next_check_at timestamptz NOT NULL DEFAULT now(),
    error         text
);

CREATE INDEX employer_sites_due ON employer_sites (next_check_at);
CREATE INDEX employer_sites_platform ON employer_sites (platform);
