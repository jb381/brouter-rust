# Web planner

The planner runs at [brouter.courses](https://brouter.courses/) and on your own server with `brouter serve --ui-dir`. It has four tabs: **Plan**, **Explore**, **Export** and **More**.

## Plan a route

- **Add stops** by searching or by tapping the map. The search also accepts coordinates, `geo:` links, and links from Google Maps, OpenStreetMap and Apple Maps, but no short links.
- **Change stops on the map**: Drag a pin to move it. Tap the route to add a stop in between. Tap a stop for its name and **Remove stop**; a right-click removes it at once.
- **Change stops in the list**: Drag a stop by its circle or use the arrows to reorder, and **×** to remove it. **Route** switches to **Direct**, a straight line to the next stop.
- **Compare** up to three alternatives to the main route.
- **Create round trip** makes a loop from a length and a direction.
- **Avoid areas** draws areas that routes go around.
- Under the route you see its road types and surfaces in kilometres. Select any bar segment or legend entry to highlight those stretches on the map and in the elevation graph; select it again to clear the highlight.

### Settings of a profile

**More → Advanced profile** shows the settings of the selected routing profile and lets you edit its `.brf` script. [Vibepacking](../fixtures/profiles2/vibepacking.brf), for example, prefers compacted paths and fine gravel. Its settings choose how far to detour for gravel, and whether you carry bags or expect wet ground.

### Elevation and climbs

Open **Elevation** below the map. Switch the route line between **Slope**, **Surface**, **Road** and **Blue**. Point at the route on the map or on the graph to see distance, height, grade, surface and road type together. Drag across the graph to highlight a section on the map and see its distance, elevation gain/loss, average grade and steepest grade, then choose **Zoom** to enlarge it. **Clear** or `Esc` removes the highlight.

Climbs are listed above the graph and rated like [on Strava](https://support.strava.com/en-us/articles/15402015-how-does-strava-categorize-climbs): length in metres × average grade in percent must be above 8,000 for category 4, 16,000 for 3, 32,000 for 2, 64,000 for 1, and 80,000 for HC. A climb is a sustained rise of more than 2%. It ends at its best point once the route falls 15 m behind that grade. The start and end can therefore differ from named climbs elsewhere.

### Dark mode

The moon or sun button at the top of the planner switches between light and dark mode, including the map. Satellite pictures stay as they are. The planner follows your system until you choose the other mode. Switch back to the system's mode, and it follows the system again.

### Keyboard

| Key | Action |
|---|---|
| `/` | Search (map focused) |
| `F` | Show the whole route (map focused) |
| Arrow keys, `+`, `-` | Move and zoom the map (map focused) |
| `Ctrl`/`⌘` + `Z` | Undo; while drawing an area, remove the last corner |
| `Ctrl`/`⌘` + `Shift` + `Z` or `Ctrl`/`⌘` + `Y` | Redo |
| `Esc` | Cancel drawing or close the open panel |

## Explore places and weather

**Explore** finds places such as water, shops and campsites within 100 m to 2 km of the route or in the visible map area. Add them as stops, or pin them to include them in the GPX file. It also shows a forecast with wind along the route, and your [Squadrats](https://squadrats.com/) tiles.

## Export and share

| Choice | Result |
|---|---|
| **Download GPX** | Track with pinned places. Turn instructions are optional, because some apps treat them as extra points. |
| **GPX with pins on route** | Places pinned at the nearest point of the track, for devices that ignore points beside it. |
| **Copy route link** | Link with stops, profile, settings and avoided areas. Pinned places, imported GPX tracks and profiles edited offline are not included. |
| **Send to another app** | Downloads a GPX and opens the import page of Garmin Connect, komoot or Strava. You select the file there. Strava needs a subscription. |
| **Other formats** | GeoJSON, KML and CSV |

## Plan a race

**More → Parcours & race** imports several GPX tracks that you have to ride, calculates the connections between them, and exports everything as one GPX file.

## Route offline

Open **More → Offline routing** and load [`.rd5` map files](https://brouter.de/brouter/segments4/). Routes are then calculated in the browser, and exports work without a connection. The built-in profiles are `tretvieh`, `fastbike`, `gravel` and `vibepacking`. Map pictures and the place search still need a connection, and reloading the page removes the files.

## Online services

Besides the BRouter server, the browser contacts these services directly:

| Service | Used for |
|---|---|
| OpenStreetMap, OpenStreetMap.de, CyclOSM, OpenTopoMap, Esri, Waymarked Trails | Map pictures of the area you view |
| Photon, Nominatim as a fallback | Address search, sent with the rough map position. Photon also names stops you set on the map. |
| Geofabrik Postpass, Overpass (`ovp.dresel.systems`, `overpass.private.coffee`) | Places in Explore |
| Open-Meteo | Weather along the route |
| Squadrats | Your collected tiles, if you connect an account |

Your GPS position is not part of the search and not part of shared links.
