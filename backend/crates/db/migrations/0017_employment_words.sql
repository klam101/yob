-- Employment type used to match letters anywhere in the title, so "Internal
-- Auditor" and "International Tax" became internships and "Provider
-- Contracting" a contract (`normalize::infer_employment` now matches whole
-- words). Fix stored jobs whose title only had those look-alike words.
UPDATE jobs SET employment_type = 'full_time'
WHERE employment_type = 'internship'
  AND title ~* '\minterna(l|tional)'
  AND title !~* '\m(interns?|internships?|co-?ops?)\M';

UPDATE jobs SET employment_type = 'full_time'
WHERE employment_type = 'contract'
  AND title ~* '\mcontract(ing|s)\M'
  AND title !~* '\m(contract|contractor|temporary|temp|freelance|fixed[- ]term)\M';
