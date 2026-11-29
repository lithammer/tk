# Separate title lookup from regex content search

A title row cannot explain a body-only match, so Search finds Items by title
and Grep shows text where it occurs. Both look across the Store because an
ambient Scope could hide the very Item being sought. Make grep patterns
regular expressions by default because changing a literal default later
would silently reinterpret metacharacters in existing scripts.
