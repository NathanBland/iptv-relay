-- Alias match key: keep '+' and join a name to its number.
--
-- normalize_channel_name removes '+', so 'ESPN+' matched the alias for
-- 'ESPN'. It also keeps the space in 'ESPN 1', so the alias 'ESPN1' did
-- not match. This key changes '+' to the word 'plus' first. Then it
-- removes a space between a letter and a digit. Aliases and channel names
-- use the same key, so a match stays symmetric.

CREATE OR REPLACE FUNCTION normalize_channel_alias_key(raw text)
RETURNS text
LANGUAGE plpgsql
IMMUTABLE
AS $$
BEGIN
    IF raw IS NULL THEN
        RETURN '';
    END IF;

    RETURN regexp_replace(
        normalize_channel_name(
            replace(
                regexp_replace(raw, '^[A-Za-z]{2,4}\s*[:|]\s*', ''),
                '+',
                ' plus '
            )
        ),
        '([a-z]) ([0-9])',
        '\1\2',
        'g'
    );
END;
$$;
