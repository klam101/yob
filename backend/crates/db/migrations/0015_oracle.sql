-- Oracle Recruiting Cloud careers sites (`core::jobs::sources::oracle`).
ALTER TABLE companies DROP CONSTRAINT companies_platform_check;
ALTER TABLE companies ADD CONSTRAINT companies_platform_check CHECK (
    platform IN ('greenhouse', 'lever', 'ashby', 'workday', 'smartrecruiters', 'workable',
                 'recruitee', 'bamboohr', 'oracle', 'external'));

-- Sites found on Oracle before it was supported only recorded the tenant;
-- check them again so they become discovery candidates with their site.
UPDATE employer_sites SET next_check_at = now() WHERE platform = 'oracle';
