# Separate title lookup from regex content search

Search finds an Item by its title, while grep finds a text match and shows
where it occurs; a body-only hit in a title row would look like a false
positive. Both look across the Store because an ambient Scope could hide the
very Item being sought. Make grep patterns regular expressions by default
because changing a literal default later would silently reinterpret
metacharacters in existing scripts.
