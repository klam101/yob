-- Companies added from boards that don't name the company (Workday, Oracle,
-- BambooHR) were named after the board token ("Erqh" for an Oracle tenant).
-- Where the careers-site detector found the board on an employer's website,
-- use that employer's name, and look its company facts up again.
UPDATE companies c
SET name = s.name, facts_checked_at = NULL
FROM (
    SELECT DISTINCT ON (platform, lower(token)) platform, lower(token) AS token, name
    FROM employer_sites
    WHERE supported AND token IS NOT NULL
    ORDER BY platform, lower(token), employees DESC NULLS LAST
) s
WHERE c.platform IN ('workday', 'oracle', 'bamboohr')
  AND s.platform = c.platform
  AND s.token = lower(c.board_token)
  AND c.name <> s.name;
