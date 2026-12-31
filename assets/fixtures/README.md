# Concept 6 sample fixtures — real licensed photography

Original, fictional titles matching the approved Concept 6 reference
(`docs/design/reference/approved-home-1920x1080.png`). Since 2026-12-28
the artwork is **real, sharp, hi-res photography** (no procedural
gradients, no AI-generated art, no copyrighted film stills), chosen per
title mood: coastal lighthouse keeper hero, orange desert road, Milky
Way figure, snowy mountains, astronaut in the ISS cupola, snowy pass
road, glasshouse interior, warm stage singer, cabin under aurora, etc.

- `manifest.json` — every title: id (`sample:<slug>`), kind, year,
  genres, shelf, seasons/episode, continue-watching progress, artwork
  filenames, fictional synopsis, `runtime_mins` / season-1 `episodes`.
  No cast/director/rating is invented for sample titles.
- `<slug>-backdrop.jpg` — **1920x1080** for every title (featured hero
  included), JPEG quality 82.
- `<slug>-poster.jpg` — **418x636**, JPEG quality 84, focal crop of the
  same source photo as the backdrop.
- Total artwork bundle: ~7.6 MB for 32 files.
- Processing per photo: focal-point crop to aspect, Lanczos resize,
  +3% saturation, +2% contrast, mild unsharp mask. Nothing else; the
  hero stays a sharp full-window photograph (any blur/gradient in the
  UI is a render-time overlay, not baked into the file).
- `generate_fixtures.py` — **retired** procedural-gradient generator;
  refuses to run without `--force-procedural` so it cannot clobber the
  licensed photos or the manifest.

The decoder (`crates/cinema-app/src/images.rs`) sniffs format from
bytes (`ImageReader::with_guessed_format`, jpeg/png/webp via GPUI's
`image` features), so JPEG is fully supported; files were renamed
`.png` -> `.jpg` and `manifest.json` + the `SAMPLE_ARTWORK` table in
`catalog.rs` updated consistently.

Sample/dev use only, behind `CHEZ_HARUO_CINEMA_SAMPLE=1`.

## Licenses (verified 2026-12-28)

- **Pexels License** (<https://www.pexels.com/license/>): all photos on
  Pexels may be downloaded and used free for personal and commercial
  purposes, modified as you like; attribution is not required but
  appreciated (given below anyway). Not allowed: selling unaltered
  copies, implying endorsement by depicted people/brands, showing
  identifiable people in an offensive way, redistributing on other
  stock platforms, trademark use. Each photo page below was opened and
  its photographer/dimensions recorded on 2026-12-28.
- **NASA** (Low Orbit): NASA material is generally not copyrighted and
  may be reproduced without permission, with NASA acknowledged as the
  source and no implied endorsement (NASA Media Usage Guidelines).
  Caveat: the frame shows an identifiable astronaut; commercial
  exploitation of a recognizable person can implicate publicity
  rights, so re-check before any commercial distribution.

## Attribution

| Title (slug) | Photographer | Source | Original size | License |
|---|---|---|---|---|
| Saltlight (`saltlight`) | Paulo Santos | <https://www.pexels.com/photo/10930275/> | 2768x1848 | Pexels |
| The Ember Road (`the-ember-road`) | Quintin Gellar | <https://www.pexels.com/photo/1899236/> | 5891x3933 | Pexels |
| The Moon Thief (`the-moon-thief`) | Aarin Husain | <https://www.pexels.com/photo/30728951/> | 3697x4621 | Pexels |
| Whiteout (`whiteout`) | Денис Лобанов | <https://www.pexels.com/photo/11104997/> | 3000x1993 | Pexels |
| Low Orbit (`low-orbit`) | NASA / ISS Expedition 58 (astronaut David Saint-Jacques in the cupola, 2019-01-15) | <https://images.nasa.gov/details/iss058e003901> | 5568x3712 | NASA, not copyrighted |
| The Pass (`the-pass`) | Ushindi Namegabe | <https://www.pexels.com/photo/10552112/> | 4487x5983 | Pexels |
| The Glasshouse (`the-glasshouse`) | Nadin Romanova | <https://www.pexels.com/photo/31665672/> | 7360x4912 | Pexels |
| Encore (`encore`) | Yan Krukau | <https://www.pexels.com/photo/9002815/> | 6000x4000 | Pexels |
| Ristola (`ristola`) | Koen Swiers | <https://www.pexels.com/photo/6386260/> | 6720x4480 | Pexels |
| The Red Wing (`the-red-wing`) | Claiton Conto | <https://www.pexels.com/photo/17217951/> | 2922x3896 | Pexels |
| Lantern Street (`lantern-street`) | Marek Piwnicki | <https://www.pexels.com/photo/23886063/> | 3140x5024 | Pexels |
| Edgewalker (`edgewalker`) | Jackson Jacob | <https://www.pexels.com/photo/19821917/> | 7008x4672 | Pexels |
| Blackwood (`blackwood`) | eberhard grossgasteiger | <https://www.pexels.com/photo/31979794/> | 4608x3072 | Pexels |
| The Boathouse (`the-boathouse`) | Denis Ba | <https://www.pexels.com/photo/5998309/> | 4727x3151 | Pexels |
| Cut to Midnight (`cut-to-midnight`) | Jane Mir | <https://www.pexels.com/photo/10398361/> | 8601x5679 | Pexels |
| Undercroft (`undercroft`) | Oleksandra Zelena | <https://www.pexels.com/photo/16054026/> | 6941x4627 | Pexels |

Notes: `cut-to-midnight` is a real rainy NYC street frame; small
incidental shop signage is visible in the backdrop (no endorsement
implied). One earlier Red Wing candidate (Pexels 1149314) was rejected
because its photo page returns 404, so photographer/license could not
be verified; the Claiton Conto frame above replaced it.
