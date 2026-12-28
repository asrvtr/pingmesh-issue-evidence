# 17: Map view

**What to build:** A Map view of the selected Mesh and protocol.
- **Coordinates:** each Metro in config has coordinates. The seed command fills them for public regions from a table that ships with the Controller; manually added sites must give them.
- **Map:** Metros on a world grid with continent labels.
  - Dot fill: the Metro's own health (30% or more of its Pairs bad, or Stale).
  - Ring: the Metro has some bad Pairs that another sick Metro doesn't explain.
  - Labels avoid overlapping, giving priority to the selected Metro and Metros that aren't Healthy.
- **Selected Metro:** arcs to every peer, coloured by Pair state, with Healthy arcs faint. A From/To switch shows outbound or inbound Pairs.
- **Side list:** every peer's p50 as a bar with a Baseline tick, nearest first. Clicking a peer selects it.
- The same model is available as JSON.

Visual reference: Map view (C) of the UI prototype on branch `prototype/pingmesh-ui-concepts`, in the Vultr theme.

**Blocked by:** 03 (Baseline and Degraded colouring), 12 (Fleet provisioning through the Vultr API).

**Status:** resolved

- [x] The seed command fills coordinates for every public region. A manually added Metro without coordinates is rejected with a clear error.
- [x] With one Probe Degraded on all its Pairs, only that Metro's dot is filled red; other Metros get no ring just because of their Pairs with it.
- [x] A Metro with a single bad Pair unrelated to a sick Metro gets a ring in that state's colour.
- [x] The arc colours for the selected Metro match the Matrix states for the same Pairs, in both directions.
- [x] The side list shows every peer with p50 and a Baseline tick; Unreachable and Stale peers are marked.
- [x] The HTML and the JSON show the same model.

## Answer

Controller-only change. Tests at Seam 2 (fake Agents, manual clock, real ClickHouse), through the JSON and the HTML: `crates/controller/tests/map.rs` (the Map) and `crates/controller/tests/map_coordinates.rs` (coordinates, seed, config check). I rendered the page with Playwright at deviceScaleFactor 1 against 34 Metros (all public regions plus one without coordinates) and looked at it: selected Metro outbound and inbound, a sick Metro, a Stale Metro.

**What was built**
- **Model** (`src/map.rs`, `MapModel`), served as JSON at `GET /api/map` and rendered by `GET /map`. The module doc has the full JSON shape and rules. Query: `family`, `protocol`, `window`/`at` (as for the Matrix), `metro` (selected, by id) and `dir` (`from` or `to`). An unknown Metro or a bad value gets a 400.
  - Per Metro: `fill`, `ring` (each `healthy|yellow|red|unreachable|stale`, ring may be null), `sick`, `bad_pairs`, `pairs`, position, `drawn`, and a top-level `undrawn` list.
  - Per peer of the selected Metro: the same `state`, `level`, `p50_ms`, `baseline_ms`, `sent`, `answered` as that Pair's Matrix cell, plus `drawn`. Peers are nearest first (Baseline, else p50, then distance, then Matrix order).
  - The model is built from `matrix_at`, so Pair states cannot differ from the Matrix.
- **Sick Metro rule** (the prototype's):
  - A Pair is bad when Unreachable or Degraded. A Metro is sick when `bad_pairs * 100 >= 30 * pairs`. `pairs` counts the Pairs of the Mesh that involve it, both directions, not N/A (so Stale and no-data Pairs count in `pairs`, not in `bad_pairs`).
  - Fill: `stale` if the Controller has no Window from the Metro; else, if sick, the worst state of its bad Pairs (unreachable > red > yellow); else healthy.
  - Ring: only on a Metro that is neither sick nor stale. It takes the worst bad Pair with a peer that is not sick.
  - Default selection: the Metro in the worst health, else the first.
- **Page** (`src/map_html.rs`): inline SVG, no script, no external requests; links for Metro, direction, Mesh, protocol and Window.
  - World grid (equirectangular, 1000 x 500 view box) with continent labels.
  - Dots show fill, with a glyph inside for every state but Healthy; rings carry a glyph too; Stale is hatched.
  - Arcs are drawn with arrowheads towards the receiver, Healthy ones faint, Stale dashed and Unreachable dotted with a pale casing.
  - Side list with p50 bar, Baseline tick and the state in words (Unreachable shows a full dark bar and "none answered", Stale a hatched track); clicking a peer selects it.
  - Label avoidance: eight places around a dot, never over another label; Healthy labels also stay off other dots and are left out if there is no room. The selected Metro is always labelled, then Metros that are not Healthy; labels carry their box in `data-box`.
  - A "Metros" list under the map links every Metro, grouped by continent, which is also where Metros without coordinates are listed (with a notice above it). The Window bar and live auto-refresh work as on the Matrix.
- **Coordinates** (`src/coordinates.rs`): a table of the 33 public regions, written by hand from the cities' locations (ids from the live `GET /v2/regions`; the full response is in `tests/fixtures/vultr/regions-all.json`).
  - `seed-metros` now writes `latitude` and `longitude` for each region. A region the table doesn't know is seeded without them and the command warns on stderr.
  - `ControllerConfig::from_toml` refuses a `[[fleet.metros]]` entry that has no position (neither its own nor a table entry for its id), gives only one of the two, or is out of range, naming the Metro.
  - A Metro's position is its own `latitude`/`longitude`, else the table, else none.
- **Shared code touched:**
  - `html.rs`: `Look` and `look` are `pub(crate)`; the view switch now carries the page's Mesh, protocol and Window.
  - `probes_page.rs`: new `view_switch_for`, with a Map entry between Matrix and Probes.
  - `navigation.rs`: `render` is now a wrapper of `render_at(path, query)`.
  - `lib.rs`: three module lines and `.merge(map_html::routes())`.
  - `theme.css`: a Map section appended.
  - `config.rs`: the coordinate check in `FleetConfig::check`.
  - `fleet.rs`: the seed writes coordinates.
  - The two ticket-12 seed tests (`fleet.rs`, `vultr.rs`) now expect the coordinates.
  - New `src/page.rs` (document head and VULTR header) is for new views.

**Tests, by criterion**
1. Seed fills coordinates for every public region; a manual Metro without them is refused: `the_seed_command_gives_every_public_region_coordinates_on_its_own_continent` (all 33, hand-checked cities, continent boxes), `a_manually_added_metro_without_coordinates_is_refused_with_a_clear_error`, `coordinates_must_come_in_pairs_and_be_on_the_globe`, `a_region_the_table_does_not_know_is_seeded_without_coordinates_and_then_refused`, `a_public_region_needs_no_coordinates_in_the_config_and_its_own_win_if_given`.
2. One Probe red on all its Pairs: `a_probe_degraded_on_all_its_pairs_is_the_only_filled_dot_and_gives_its_peers_no_ring` (JSON and HTML); fill takes the worst state: `the_dot_fill_is_the_worst_state_among_a_sick_metros_bad_pairs`; the 30% edge (3 of 10 sick, 2 of 10 not): `a_metro_is_sick_at_exactly_30_percent_of_its_pairs_bad_and_not_below`.
3. A single unrelated bad Pair rings both ends in its colour: `a_single_bad_pair_unrelated_to_a_sick_metro_rings_both_its_ends_in_its_colour` (also checks the glyph and the tooltip); with a sick Metro elsewhere: `a_bad_pair_between_two_healthy_metros_still_rings_when_a_third_is_sick`; Stale: `a_metro_with_no_fresh_results_is_stale_and_its_pairs_are_not_counted_as_bad`.
4. Arc colours match the Matrix in both directions: `the_selected_metros_arcs_match_the_matrix_in_both_directions` (every field of each peer equals the Matrix cell, hand-worked states in both directions, arc `data-state`, level, classes and direction).
5. Side list: `the_side_list_shows_every_peer_with_p50_and_a_baseline_tick_and_marks_unreachable_and_stale` (bar and tick positions are hand-worked); Stale in `a_metro_with_no_fresh_results...`.
6. HTML and JSON agree: every HTML test compares the page to the JSON of the same request; links in `clicking_a_peer_or_a_dot_selects_it_and_the_links_keep_mesh_protocol_direction_and_window`.
- Also: positions from config, then the table, else listed and not drawn (`metros_get_their_position_from_config_else_the_shipped_table_and_the_rest_are_listed_not_drawn`); no scripts, no external requests, continent labels, refresh only on live pages; state never by colour alone; label collision (`labels_never_overlap...`, `when_the_room_runs_out...`); default selection; 400s.

Mutation checks (each made a test fail, then was restored): `>=` to `>` in the sick rule; ring counting sick peers; fill taking the least severe state; direction swapped; peer order reversed or unsorted; Stale fill dropped; label priority removed; Window dropped from links; Baseline tick dropped; arc class wrong; config check removed; one table sign flipped; seed without coordinates. The selected-first sort key is redundant in the scenarios I could build (the selected dot's larger margin finds room anyway); the "selected always labelled" fallback is covered only by its own assertion.

**Notes for later tickets**
- Triage (16) can use `page::open` / `page::close_header` and `probes_page::view_switch_for` (add its own entry there).
- The Map is not clickable from the Matrix cells or Triage yet; the Map takes `?metro=ID` for that.
- Static `[[probes]]` have no coordinates of their own: they use the table by id, else are listed and not drawn. Adding `latitude`/`longitude` to `ProbeConfig` would have broken other tickets' struct literals, so I left it.
- The shipped table is by city, not by data centre. Check the positions if the map ever shows street-level distances.
- No coastlines: the grid and continent labels are all the map draws.
