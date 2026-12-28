# Metro display order: alphabetical within continent, canonical continents

Issue #23: the Matrix (and every other view, through `crates/controller/src/order.rs`) listed Metros in config order, and continents in the order they first appeared. Two Controllers with the same Probes but differently ordered config files drew different Matrices, and a newly added Metro landed at the end of its continent's block.

## Decision

- Metros are sorted alphabetically within each continent: case-insensitive, with the exact Metro id as a tiebreak so `Ams`/`ams` are still deterministic. Grouping by continent is kept, so regional faults stay contiguous blocks.
- Continents come in a fixed canonical order, the same one the Map already uses: North America, South America, Europe, Africa, Asia, Australia. Any other named continent sorts after those six, alphabetically. Continent grouping uses the exact spelling with surrounding whitespace trimmed, while matching to the canonical six is case-insensitive.
- Probes without a continent (or with a blank one) form one last group, sorted alphabetically too. An empty `continent` key is refused at the config/Inventory parse boundary so it cannot disagree with the `null` continent the API shows.
- Longitude was considered (it would keep neighbours on the wire adjacent), but rejected: the display order operates on the Probe config, which has no coordinates, and alphabetical order is stable across re-surveys and new Metros.

`Controller::probes()` still returns config/Inventory order for non-display uses (collection, peer lists, health queries); ordering remains a view concern owned by `order`.

## Consequences

- The JSON and HTML of the Matrix, Map, Probes page and Triage thumbnail change to the new order, but their shapes do not.
- Two differently ordered configs with the same Probes draw the same display.
- Adding a Metro inserts it alphabetically within its continent instead of at the end.
- Adding a continent to the Map's `CONTINENTS` table must also update `order::CONTINENT_ORDER`; one unit test asserts the two tables match, and another in `coordinates` asserts every shipped public region's continent is in `CONTINENT_ORDER`.
