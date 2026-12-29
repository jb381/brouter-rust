#!/usr/bin/env python3
"""Deterministic generator for the Central Europe route test & benchmark suite.

Generates a diverse corpus spanning all 4 tiles (E5_N45, E5_N50, E10_N45, E10_N50),
all 15 standard activity profiles, micro-to-ultra distances (200m to 600km), 2-to-32
waypoint multi-step routes, same-corridor multi-profile matrices, alternatives,
circular/polygon/polyline no-gos (including dense stress cases), profile parameter
overrides, turn instruction modes, all 4 output formats (GeoJSON/GPX/KML/CSV),
roundtrips, point queries, and deterministic stratified presets (smoke/quick/medium/full).

Auxiliary network profiles (`rail`, `river`) are deliberately *not* part of the
standard routing-profile matrix (`ALL_PROFILES`): they are map-analysis / network
profiles rather than travel-mode activity profiles and are exercised separately.
"""

from __future__ import annotations

import argparse
import copy
import hashlib
import json
import math
import random
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Any


ALL_PROFILES = [
    "trekking",
    "fastbike",
    "fastbike-verylowtraffic",
    "gravel",
    "mtb",
    "hiking-mountain",
    "car-vario",
    "car-vario-nocost",
    "moped",
    "shortest",
    "skating",
    "vm-forum-liegerad-schnell",
    "vm-forum-velomobil-schnell",
    "tretvieh",
    "vibepacking",
]

# Auxiliary network-analysis profiles: documented here, intentionally excluded from
# the 15-profile standard routing matrix above.
AUXILIARY_NETWORK_PROFILES = ["rail", "river"]

ROAD_LONG_PROFILES = [
    "trekking",
    "fastbike",
    "fastbike-verylowtraffic",
    "gravel",
    "car-vario",
    "car-vario-nocost",
    "moped",
    "vm-forum-liegerad-schnell",
    "vm-forum-velomobil-schnell",
    "shortest",
    "tretvieh",
    "vibepacking",
]

ULTRA_PROFILES = [
    "fastbike",
    "trekking",
    "car-vario",
    "car-vario-nocost",
    "vm-forum-velomobil-schnell",
    "gravel",
    "moped",
    "tretvieh",
    "vibepacking",
]

REQUIRED_TILES = ["E5_N45", "E5_N50", "E10_N45", "E10_N50"]

TILE_BOUNDS: dict[str, dict[str, float]] = {
    "E5_N45": {"min_lon": 5.0, "min_lat": 45.0, "max_lon": 10.0, "max_lat": 50.0},
    "E5_N50": {"min_lon": 5.0, "min_lat": 50.0, "max_lon": 10.0, "max_lat": 55.0},
    "E10_N45": {"min_lon": 10.0, "min_lat": 45.0, "max_lon": 15.0, "max_lat": 50.0},
    "E10_N50": {"min_lon": 10.0, "min_lat": 50.0, "max_lon": 15.0, "max_lat": 55.0},
}

CATEGORIES = [
    "micro",
    "short",
    "medium",
    "long",
    "ultra",
    "multi_step",
    "profile_matrix",
    "alternatives",
    "nogos",
    "profile_overrides",
    "formats_and_hints",
    "roundtrip",
    "point_query",
]

SCHEMA_REVISION = 2
DEFAULT_SEED = 20261212
DEFAULT_OUT_PATH = Path("fixtures/route-suite/routes.json")
MAX_NOGO_CIRCLES = 256
MAX_NOGO_SHAPES = 256
MAX_NOGO_SHAPE_VERTICES = 8192


@dataclass(frozen=True)
class Place:
    slug: str
    lon: float
    lat: float
    region: str
    terrain: str


# 140+ real cities, towns, mountain villages & alpine passes inside lon 5.1..14.9, lat 45.1..54.8
PLACES: list[Place] = [
    # --- Rhine-Main (E5_N50 / E5_N45 seam) ---
    Place("frankfurt", 8.6821, 50.1109, "rhine_main", "urban"),
    Place("wiesbaden", 8.2398, 50.0782, "rhine_main", "urban"),
    Place("mainz", 8.2473, 49.9929, "rhine_main", "urban"),
    Place("darmstadt", 8.6512, 49.8728, "rhine_main", "urban"),
    Place("offenbach", 8.7665, 50.1006, "rhine_main", "urban"),
    Place("hanau", 8.9169, 50.1328, "rhine_main", "flat"),
    Place("bad_homburg", 8.6181, 50.2268, "rhine_main", "hilly"),
    Place("aschaffenburg", 9.1521, 49.9770, "rhine_main", "hilly"),
    Place("ruesselsheim", 8.4218, 49.9950, "rhine_main", "flat"),
    Place("bad_nauheim", 8.7495, 50.3666, "rhine_main", "hilly"),
    Place("giessen", 8.6755, 50.5841, "rhine_main", "hilly"),
    Place("marburg", 8.7707, 50.8022, "rhine_main", "hilly"),
    Place("limburg", 8.0633, 50.3887, "rhine_main", "hilly"),
    Place("ruedesheim", 7.9233, 49.9788, "rhine_main", "hilly"),
    Place("dreieich", 8.6960, 50.0189, "rhine_main", "flat"),
    # --- Rhine-Ruhr & Rhineland (E5_N50) ---
    Place("cologne", 6.9570, 50.9375, "rhine_ruhr", "urban"),
    Place("bonn", 7.0982, 50.7374, "rhine_ruhr", "urban"),
    Place("duesseldorf", 6.7735, 51.2277, "rhine_ruhr", "urban"),
    Place("essen", 7.0116, 51.4556, "rhine_ruhr", "urban"),
    Place("dortmund", 7.4653, 51.5136, "rhine_ruhr", "urban"),
    Place("duisburg", 6.7623, 51.4344, "rhine_ruhr", "urban"),
    Place("bochum", 7.2162, 51.4818, "rhine_ruhr", "urban"),
    Place("wuppertal", 7.1508, 51.2562, "rhine_ruhr", "hilly"),
    Place("aachen", 6.0839, 50.7753, "rhine_ruhr", "hilly"),
    Place("muenster", 7.6261, 51.9607, "rhine_ruhr", "flat"),
    Place("bielefeld", 8.5325, 52.0302, "rhine_ruhr", "hilly"),
    Place("paderborn", 8.7575, 51.7189, "rhine_ruhr", "hilly"),
    Place("koblenz", 7.5890, 50.3569, "rhine_ruhr", "hilly"),
    Place("siegen", 8.0243, 50.8748, "rhine_ruhr", "hilly"),
    Place("trier", 6.6371, 49.7499, "rhine_ruhr", "hilly"),
    Place("cochem", 7.1667, 50.1469, "rhine_ruhr", "hilly"),
    # --- Benelux (E5_N50) ---
    Place("utrecht", 5.1214, 52.0907, "benelux", "flat"),
    Place("eindhoven", 5.4697, 51.4416, "benelux", "flat"),
    Place("maastricht", 5.6910, 50.8514, "benelux", "flat"),
    Place("groningen", 6.5665, 53.2194, "benelux", "flat"),
    Place("arnhem", 5.8987, 51.9851, "benelux", "flat"),
    Place("nijmegen", 5.8528, 51.8426, "benelux", "flat"),
    Place("zwolle", 6.0830, 52.5168, "benelux", "flat"),
    Place("enschede", 6.8937, 52.2215, "benelux", "flat"),
    Place("liege", 5.5797, 50.6326, "benelux", "hilly"),
    Place("luxembourg", 6.1319, 49.6116, "benelux", "hilly"),
    Place("bastogne", 5.7184, 50.0036, "benelux", "hilly"),
    Place("hasselt", 5.3378, 50.9307, "benelux", "flat"),
    # --- North Germany (E5_N50 & E10_N50) ---
    Place("hamburg", 9.9937, 53.5511, "north_germany", "urban"),
    Place("bremen", 8.8017, 53.0793, "north_germany", "flat"),
    Place("hannover", 9.7320, 52.3759, "north_germany", "flat"),
    Place("kiel", 10.1228, 54.3233, "north_germany", "flat"),
    Place("luebeck", 10.6866, 53.8655, "north_germany", "flat"),
    Place("flensburg", 9.4469, 54.7937, "north_germany", "flat"),
    Place("oldenburg", 8.2146, 53.1435, "north_germany", "flat"),
    Place("osnabrueck", 8.0472, 52.2799, "north_germany", "flat"),
    Place("braunschweig", 10.5268, 52.2689, "north_germany", "flat"),
    Place("wolfsburg", 10.7865, 52.4227, "north_germany", "flat"),
    Place("lueneburg", 10.4115, 53.2464, "north_germany", "flat"),
    Place("schwerin", 11.4012, 53.6355, "north_germany", "flat"),
    Place("rostock", 12.0991, 54.0924, "north_germany", "flat"),
    Place("stralsund", 13.0818, 54.3091, "north_germany", "flat"),
    Place("goettingen", 9.9158, 51.5413, "north_germany", "hilly"),
    Place("kassel", 9.4797, 51.3127, "north_germany", "hilly"),
    Place("celle", 10.0805, 52.6241, "north_germany", "flat"),
    # --- Berlin & Brandenburg (E10_N50) ---
    Place("berlin", 13.4050, 52.5200, "berlin_brandenburg", "urban"),
    Place("potsdam", 13.0645, 52.3906, "berlin_brandenburg", "flat"),
    Place("brandenburg", 12.5631, 52.4125, "berlin_brandenburg", "flat"),
    Place("magdeburg", 11.6276, 52.1205, "berlin_brandenburg", "flat"),
    Place("halle", 11.9690, 51.4828, "berlin_brandenburg", "flat"),
    Place("dessau", 12.2455, 51.8386, "berlin_brandenburg", "flat"),
    Place("cottbus", 14.3329, 51.7563, "berlin_brandenburg", "flat"),
    Place("frankfurt_oder", 14.5506, 52.3471, "berlin_brandenburg", "flat"),
    Place("neuruppin", 12.8002, 52.9222, "berlin_brandenburg", "flat"),
    Place("wittenberg", 12.6484, 51.8671, "berlin_brandenburg", "flat"),
    Place("oranienburg", 13.2369, 52.7545, "berlin_brandenburg", "flat"),
    # --- Saxony, Thuringia & Bohemia (E10_N50) ---
    Place("leipzig", 12.3731, 51.3397, "saxony_bohemia", "urban"),
    Place("dresden", 13.7373, 51.0504, "saxony_bohemia", "urban"),
    Place("chemnitz", 12.9214, 50.8278, "saxony_bohemia", "hilly"),
    Place("erfurt", 11.0299, 50.9848, "saxony_bohemia", "hilly"),
    Place("weimar", 11.3235, 50.9795, "saxony_bohemia", "hilly"),
    Place("jena", 11.5892, 50.9271, "saxony_bohemia", "hilly"),
    Place("gera", 12.0825, 50.8803, "saxony_bohemia", "hilly"),
    Place("zwickau", 12.4964, 50.7189, "saxony_bohemia", "hilly"),
    Place("bautzen", 14.4239, 51.1813, "saxony_bohemia", "hilly"),
    Place("meissen", 13.4712, 51.1636, "saxony_bohemia", "hilly"),
    Place("pirna", 13.9410, 50.9624, "saxony_bohemia", "hilly"),
    Place("prague", 14.4378, 50.0755, "saxony_bohemia", "urban"),
    Place("plzen", 13.3736, 49.7384, "saxony_bohemia", "hilly"),
    Place("karlovy_vary", 12.8712, 50.2327, "saxony_bohemia", "hilly"),
    Place("usti", 14.0323, 50.6607, "saxony_bohemia", "hilly"),
    # --- Harz & Central Uplands (E10_N50 / E5_N50) ---
    Place("goslar", 10.4290, 51.9060, "harz_central", "mountain"),
    Place("wernigerode", 10.7853, 51.8350, "harz_central", "mountain"),
    Place("quedlinburg", 11.1474, 51.7896, "harz_central", "hilly"),
    Place("braunlage", 10.6105, 51.7259, "harz_central", "mountain"),
    Place("clausthal", 10.3358, 51.8051, "harz_central", "mountain"),
    Place("bad_harzburg", 10.5620, 51.8806, "harz_central", "mountain"),
    Place("eisenach", 10.3245, 50.9746, "harz_central", "hilly"),
    Place("fulda", 9.6752, 50.5558, "harz_central", "hilly"),
    Place("suhl", 10.6941, 50.6107, "harz_central", "mountain"),
    # --- Rhine-Neckar, Swabia & Franconia (E5_N45 / E10_N45 / seam) ---
    Place("heidelberg", 8.6724, 49.3988, "swabia_franconia", "hilly"),
    Place("mannheim", 8.4660, 49.4875, "swabia_franconia", "flat"),
    Place("karlsruhe", 8.4037, 49.0069, "swabia_franconia", "flat"),
    Place("stuttgart", 9.1829, 48.7758, "swabia_franconia", "hilly"),
    Place("heilbronn", 9.2165, 49.1427, "swabia_franconia", "hilly"),
    Place("tuebingen", 9.0576, 48.5216, "swabia_franconia", "hilly"),
    Place("ulm", 9.9876, 48.4011, "swabia_franconia", "hilly"),
    Place("reutlingen", 9.2111, 48.4914, "swabia_franconia", "hilly"),
    Place("wuerzburg", 9.9534, 49.7913, "swabia_franconia", "hilly"),
    Place("bamberg", 10.9028, 49.8988, "swabia_franconia", "hilly"),
    Place("bayreuth", 11.5713, 49.9456, "swabia_franconia", "hilly"),
    Place("nuremberg", 11.0767, 49.4521, "swabia_franconia", "urban"),
    Place("erlangen", 11.0078, 49.5897, "swabia_franconia", "flat"),
    Place("regensburg", 12.1016, 49.0134, "swabia_franconia", "hilly"),
    Place("rothenburg", 10.1790, 49.3780, "swabia_franconia", "hilly"),
    Place("schweinfurt", 10.2217, 50.0492, "swabia_franconia", "hilly"),
    Place("coburg", 10.9627, 50.2581, "swabia_franconia", "hilly"),
    # --- Black Forest & Alsace (E5_N45) ---
    Place("freiburg", 7.8421, 47.9990, "black_forest", "mountain"),
    Place("titisee", 8.1558, 47.9022, "black_forest", "mountain"),
    Place("offenburg", 7.9445, 48.4735, "black_forest", "hilly"),
    Place("baden_baden", 8.2407, 48.7606, "black_forest", "mountain"),
    Place("konstanz", 9.1732, 47.6779, "black_forest", "flat"),
    Place("singen", 8.8398, 47.7627, "black_forest", "hilly"),
    Place("donaueschingen", 8.4981, 47.9531, "black_forest", "mountain"),
    Place("triberg", 8.2323, 48.1304, "black_forest", "mountain"),
    Place("loerrach", 7.6615, 47.6156, "black_forest", "hilly"),
    Place("basel", 7.5886, 47.5596, "alsace", "urban"),
    Place("strasbourg", 7.7521, 48.5734, "alsace", "flat"),
    Place("colmar", 7.3585, 48.0794, "alsace", "flat"),
    Place("mulhouse", 7.3359, 47.7508, "alsace", "flat"),
    Place("nancy", 6.1844, 48.6921, "alsace", "hilly"),
    Place("metz", 6.1757, 49.1193, "alsace", "hilly"),
    Place("besancon", 6.0241, 47.2378, "alsace", "hilly"),
    Place("gerardmer", 6.8781, 48.0725, "alsace", "mountain"),
    Place("belfort", 6.8628, 47.6380, "alsace", "hilly"),
    # --- Bavaria & Foothills (E10_N45) ---
    Place("munich", 11.5755, 48.1372, "bavaria", "urban"),
    Place("augsburg", 10.8978, 48.3705, "bavaria", "flat"),
    Place("starnberg", 11.3404, 47.9972, "bavaria", "hilly"),
    Place("garmisch", 11.0955, 47.4917, "bavaria", "alpine"),
    Place("rosenheim", 12.1281, 47.8561, "bavaria", "hilly"),
    Place("passau", 13.4319, 48.5667, "bavaria", "hilly"),
    Place("landshut", 12.1522, 48.5442, "bavaria", "flat"),
    Place("ingolstadt", 11.4310, 48.7630, "bavaria", "flat"),
    Place("kempten", 10.3168, 47.7286, "bavaria", "mountain"),
    Place("fuessen", 10.7004, 47.5696, "bavaria", "alpine"),
    Place("oberstdorf", 10.2793, 47.4099, "bavaria", "alpine"),
    Place("berchtesgaden", 13.0001, 47.6302, "bavaria", "alpine"),
    Place("bad_toelz", 11.5567, 47.7604, "bavaria", "mountain"),
    Place("tegernsee", 11.7556, 47.7077, "bavaria", "mountain"),
    Place("lindau", 9.6843, 47.5461, "bavaria", "flat"),
    Place("mittenwald", 11.2621, 47.4418, "bavaria", "alpine"),
    # --- Swiss Plateau & Swiss Alps (E5_N45) ---
    Place("zurich", 8.5417, 47.3769, "swiss_alps", "urban"),
    Place("winterthur", 8.7241, 47.4988, "swiss_alps", "hilly"),
    Place("bern", 7.4474, 46.9480, "swiss_alps", "hilly"),
    Place("lucerne", 8.3093, 47.0502, "swiss_alps", "mountain"),
    Place("interlaken", 7.8632, 46.6863, "swiss_alps", "alpine"),
    Place("grindelwald", 8.0414, 46.6242, "swiss_alps", "alpine"),
    Place("thun", 7.6280, 46.7580, "swiss_alps", "mountain"),
    Place("zug", 8.5155, 47.1662, "swiss_alps", "hilly"),
    Place("st_gallen", 9.3767, 47.4245, "swiss_alps", "mountain"),
    Place("schaffhausen", 8.6380, 47.6959, "swiss_alps", "hilly"),
    Place("chur", 9.5329, 46.8508, "swiss_alps", "alpine"),
    Place("davos", 9.8355, 46.8027, "swiss_alps", "alpine"),
    Place("st_moritz", 9.8355, 46.4908, "swiss_alps", "alpine"),
    Place("andermatt", 8.5940, 46.6368, "swiss_alps", "alpine"),
    Place("visp", 7.8819, 46.2923, "swiss_alps", "alpine"),
    Place("brig", 7.9876, 46.3159, "swiss_alps", "alpine"),
    Place("sion", 7.3591, 46.2331, "swiss_alps", "alpine"),
    Place("lausanne", 6.6323, 46.5197, "swiss_alps", "hilly"),
    Place("geneva", 6.1432, 46.2044, "swiss_alps", "urban"),
    Place("neuchatel", 6.9293, 46.9900, "swiss_alps", "hilly"),
    Place("fribourg", 7.1620, 46.8065, "swiss_alps", "hilly"),
    Place("lugano", 8.9511, 46.0037, "swiss_alps", "alpine"),
    Place("bellinzona", 9.0243, 46.1944, "swiss_alps", "alpine"),
    Place("locarno", 8.7995, 46.1709, "swiss_alps", "alpine"),
    # --- Austrian Alps (E10_N45) ---
    Place("innsbruck", 11.3928, 47.2692, "austrian_alps", "alpine"),
    Place("salzburg", 13.0550, 47.8095, "austrian_alps", "mountain"),
    Place("bregenz", 9.7471, 47.5031, "austrian_alps", "mountain"),
    Place("feldkirch", 9.5936, 47.2331, "austrian_alps", "alpine"),
    Place("kufstein", 12.1708, 47.5830, "austrian_alps", "mountain"),
    Place("kitzbuehel", 12.3913, 47.4492, "austrian_alps", "alpine"),
    Place("zell_am_see", 12.7968, 47.3235, "austrian_alps", "alpine"),
    Place("lienz", 12.7690, 46.8289, "austrian_alps", "alpine"),
    Place("villach", 13.8558, 46.6111, "austrian_alps", "alpine"),
    Place("klagenfurt", 14.3053, 46.6247, "austrian_alps", "mountain"),
    Place("imst", 10.7380, 47.2400, "austrian_alps", "alpine"),
    Place("landeck", 10.5666, 47.1398, "austrian_alps", "alpine"),
    Place("mayrhofen", 11.8634, 47.1670, "austrian_alps", "alpine"),
    Place("seefeld", 11.1890, 47.3292, "austrian_alps", "alpine"),
    # --- Northern Italy & Dolomites (E5_N45 & E10_N45) ---
    Place("bolzano", 11.3548, 46.4983, "northern_italy", "alpine"),
    Place("merano", 11.1594, 46.6713, "northern_italy", "alpine"),
    Place("bressanone", 11.6560, 46.7150, "northern_italy", "alpine"),
    Place("trento", 11.1217, 46.0748, "northern_italy", "alpine"),
    Place("rovereto", 11.0403, 45.8906, "northern_italy", "mountain"),
    Place("verona", 10.9916, 45.4384, "northern_italy", "flat"),
    Place("brescia", 10.2118, 45.5416, "northern_italy", "flat"),
    Place("bergamo", 9.6773, 45.6983, "northern_italy", "hilly"),
    Place("milan", 9.1900, 45.4642, "northern_italy", "urban"),
    Place("como", 9.0852, 45.8081, "northern_italy", "mountain"),
    Place("lecco", 9.3977, 45.8566, "northern_italy", "mountain"),
    Place("sondrio", 9.8788, 46.1699, "northern_italy", "alpine"),
    Place("cortina", 12.1357, 46.5405, "northern_italy", "alpine"),
    Place("belluno", 12.2167, 46.1425, "northern_italy", "alpine"),
    Place("udine", 13.2346, 46.0711, "northern_italy", "flat"),
    Place("treviso", 12.2495, 45.6640, "northern_italy", "flat"),
    Place("padua", 11.8825, 45.4150, "northern_italy", "flat"),
    Place("mestre", 12.2419, 45.4906, "northern_italy", "flat"),
    Place("vicenza", 11.5453, 45.5455, "northern_italy", "flat"),
    Place("mantua", 10.7914, 45.1564, "northern_italy", "flat"),
    Place("novara", 8.6196, 45.4469, "northern_italy", "flat"),
    Place("turin", 7.6869, 45.0703, "northern_italy", "urban"),
    Place("aosta", 7.3131, 45.7349, "northern_italy", "alpine"),
]

PLACE_BY_SLUG: dict[str, Place] = {p.slug: p for p in PLACES}

# Urban sub-neighborhoods for micro (0.2-2km) & short (2-15km) city routes
CITY_POINTS: dict[str, tuple[str, list[tuple[str, float, float]]]] = {
    "frankfurt": (
        "rhine_main",
        [
            ("roemer", 8.6821, 50.1109),
            ("hbf", 8.6658, 50.1072),
            ("bockenheim", 8.6512, 50.1155),
            ("sachsenhausen", 8.6850, 50.1010),
            ("bornheim", 8.7055, 50.1255),
            ("ostend", 8.7120, 50.1095),
            ("westend", 8.6650, 50.1200),
            ("nordend", 8.6880, 50.1240),
            ("niederrad", 8.6410, 50.0880),
            ("hoechst", 8.5455, 50.1005),
            ("oberrad", 8.7260, 50.0990),
            ("eschersheim", 8.6540, 50.1560),
        ],
    ),
    "munich": (
        "bavaria",
        [
            ("marienplatz", 11.5755, 48.1372),
            ("hbf", 11.5583, 48.1402),
            ("schwabing", 11.5860, 48.1620),
            ("neuhausen", 11.5340, 48.1520),
            ("haidhausen", 11.5980, 48.1310),
            ("sendling", 11.5420, 48.1170),
            ("bogenhausen", 11.6130, 48.1510),
            ("olympiapark", 11.5518, 48.1755),
            ("pasing", 11.4614, 48.1495),
            ("giesing", 11.5800, 48.1110),
            ("englischer_garten", 11.5920, 48.1530),
        ],
    ),
    "berlin": (
        "berlin_brandenburg",
        [
            ("alex", 13.4132, 52.5219),
            ("brandenburg_gate", 13.3777, 52.5163),
            ("kreuzberg", 13.4030, 52.4990),
            ("prenzlauer_berg", 13.4210, 52.5390),
            ("charlottenburg", 13.3040, 52.5165),
            ("friedrichshain", 13.4540, 52.5155),
            ("neukoelln", 13.4350, 52.4810),
            ("moabit", 13.3440, 52.5280),
            ("schoeneberg", 13.3560, 52.4840),
            ("wedding", 13.3640, 52.5490),
            ("spandau", 13.2000, 52.5360),
            ("koepenick", 13.5750, 52.4460),
        ],
    ),
    "hamburg": (
        "north_germany",
        [
            ("rathaus", 9.9924, 53.5503),
            ("altona", 9.9350, 53.5520),
            ("eimsbuettel", 9.9540, 53.5760),
            ("winterhude", 10.0020, 53.5880),
            ("hafencity", 9.9970, 53.5410),
            ("st_pauli", 9.9630, 53.5520),
            ("barmbek", 10.0440, 53.5860),
            ("harburg", 9.9815, 53.4628),
            ("wandsbek", 10.0720, 53.5730),
            ("blankenese", 9.8120, 53.5620),
        ],
    ),
    "cologne": (
        "rhine_ruhr",
        [
            ("dom", 6.9570, 50.9375),
            ("deutz", 6.9775, 50.9355),
            ("ehrenfeld", 6.9195, 50.9500),
            ("suedstadt", 6.9600, 50.9220),
            ("nippes", 6.9530, 50.9640),
            ("lindenthal", 6.9130, 50.9280),
            ("muelheim", 7.0040, 50.9620),
            ("rodenkirchen", 6.9930, 50.8920),
        ],
    ),
    "zurich": (
        "swiss_alps",
        [
            ("hb", 8.5417, 47.3769),
            ("bellevue", 8.5450, 47.3667),
            ("enge", 8.5310, 47.3640),
            ("oerlikon", 8.5440, 47.4110),
            ("wiedikon", 8.5180, 47.3710),
            ("altstetten", 8.4880, 47.3910),
            ("seefeld", 8.5540, 47.3570),
            ("hoengg", 8.4970, 47.4020),
        ],
    ),
    "stuttgart": (
        "swabia_franconia",
        [
            ("schlossplatz", 9.1829, 48.7758),
            ("bad_cannstatt", 9.2170, 48.8050),
            ("west", 9.1560, 48.7740),
            ("vaihingen", 9.1100, 48.7290),
            ("degerloch", 9.1700, 48.7490),
            ("feuerbach", 9.1580, 48.8110),
            ("ost", 9.2050, 48.7840),
        ],
    ),
    "nuremberg": (
        "swabia_franconia",
        [
            ("hauptmarkt", 11.0770, 49.4540),
            ("gostenhof", 11.0570, 49.4480),
            ("johannis", 11.0600, 49.4610),
            ("maxfeld", 11.0840, 49.4660),
            ("dutzendteich", 11.1130, 49.4290),
            ("fuerth_border", 11.0150, 49.4680),
        ],
    ),
    "leipzig": (
        "saxony_bohemia",
        [
            ("markt", 12.3747, 51.3403),
            ("plagwitz", 12.3320, 51.3310),
            ("connewitz", 12.3750, 51.3090),
            ("gohlis", 12.3680, 51.3640),
            ("reudnitz", 12.4040, 51.3350),
            ("lindenau", 12.3340, 51.3440),
        ],
    ),
    "dresden": (
        "saxony_bohemia",
        [
            ("altstadt", 13.7380, 51.0510),
            ("neustadt", 13.7510, 51.0660),
            ("blasewitz", 13.8060, 51.0530),
            ("striesen", 13.7900, 51.0440),
            ("plauen", 13.7040, 51.0280),
            ("cotta", 13.6860, 51.0560),
        ],
    ),
    "prague": (
        "saxony_bohemia",
        [
            ("staromestske", 14.4214, 50.0875),
            ("mala_strana", 14.4040, 50.0880),
            ("vinohrady", 14.4440, 50.0750),
            ("karlin", 14.4510, 50.0930),
            ("smichov", 14.4040, 50.0710),
            ("holesovice", 14.4420, 50.1040),
            ("dejvice", 14.3940, 50.1000),
        ],
    ),
    "milan": (
        "northern_italy",
        [
            ("duomo", 9.1900, 45.4642),
            ("brera", 9.1880, 45.4720),
            ("navigli", 9.1760, 45.4510),
            ("centrale", 9.2040, 45.4859),
            ("porta_romana", 9.2020, 45.4520),
            ("sempione", 9.1730, 45.4760),
            ("lambrate", 9.2370, 45.4840),
        ],
    ),
    "basel": (
        "alsace",
        [
            ("marktplatz", 7.5880, 47.5582),
            ("kleinbasel", 7.5960, 47.5640),
            ("gundeldingen", 7.5890, 47.5440),
            ("st_johann", 7.5760, 47.5680),
            ("riehen", 7.6480, 47.5850),
            ("muttenz", 7.6460, 47.5230),
        ],
    ),
    "strasbourg": (
        "alsace",
        [
            ("cathedrale", 7.7507, 48.5818),
            ("petite_france", 7.7420, 48.5810),
            ("krutenau", 7.7580, 48.5790),
            ("orangerie", 7.7770, 48.5910),
            ("neudorf", 7.7620, 48.5650),
            ("schiltigheim", 7.7490, 48.6060),
        ],
    ),
    "freiburg": (
        "black_forest",
        [
            ("muenster", 7.8529, 47.9955),
            ("wiehre", 7.8540, 47.9860),
            ("herdern", 7.8610, 48.0080),
            ("stuehlinger", 7.8350, 47.9980),
            ("vauban", 7.8260, 47.9750),
            ("littenweiler", 7.8930, 47.9860),
        ],
    ),
    "innsbruck": (
        "austrian_alps",
        [
            ("altstadt", 11.3933, 47.2686),
            ("wilten", 11.3970, 47.2580),
            ("pradl", 11.4100, 47.2650),
            ("hoetting", 11.3830, 47.2740),
            ("igls", 11.4110, 47.2320),
            ("hall", 11.5060, 47.2810),
        ],
    ),
    "salzburg": (
        "austrian_alps",
        [
            ("domplatz", 13.0450, 47.8008),
            ("neustadt", 13.0450, 47.8060),
            ("nonntal", 13.0520, 47.7910),
            ("maxglan", 13.0200, 47.8010),
            ("aigen", 13.0810, 47.7850),
            ("hellbrunn", 13.0610, 47.7620),
        ],
    ),
    "hannover": (
        "north_germany",
        [
            ("kroepcke", 9.7380, 52.3745),
            ("linden", 9.7130, 52.3690),
            ("list", 9.7570, 52.3900),
            ("suedstadt", 9.7540, 52.3610),
            ("herrenhausen", 9.6980, 52.3910),
            ("maschsee", 9.7420, 52.3520),
        ],
    ),
    "duesseldorf": (
        "rhine_ruhr",
        [
            ("altstadt", 6.7740, 51.2260),
            ("oberkassel", 6.7540, 51.2310),
            ("bilk", 6.7740, 51.2090),
            ("pempelfort", 6.7830, 51.2370),
            ("flingern", 6.8040, 51.2270),
            ("kaiserswerth", 6.7370, 51.3000),
        ],
    ),
    "utrecht": (
        "benelux",
        [
            ("dom", 5.1214, 52.0907),
            ("lombok", 5.0980, 52.0930),
            ("oudwijk", 5.1370, 52.0910),
            ("overvecht", 5.1180, 52.1150),
            ("lunetten", 5.1350, 52.0650),
            ("leidsche_rijn", 5.0660, 52.0950),
        ],
    ),
    "bern": (
        "swiss_alps",
        [
            ("zytglogge", 7.4478, 46.9480),
            ("breitenrain", 7.4520, 46.9580),
            ("kirchenfeld", 7.4500, 46.9400),
            ("laenggasse", 7.4340, 46.9530),
            ("buempliz", 7.3920, 46.9420),
            ("ostermundigen", 7.4840, 46.9560),
        ],
    ),
    "heidelberg": (
        "swabia_franconia",
        [
            ("altstadt", 8.7060, 49.4122),
            ("neuenheim", 8.6930, 49.4180),
            ("bergheim", 8.6850, 49.4090),
            ("handschuhsheim", 8.6880, 49.4310),
            ("rohrbach", 8.6890, 49.3800),
            ("ziegelhausen", 8.7580, 49.4170),
        ],
    ),
    "bolzano": (
        "northern_italy",
        [
            ("waltherplatz", 11.3548, 46.4983),
            ("gries", 11.3370, 46.5030),
            ("oltrisarco", 11.3440, 46.4840),
            ("don_bosco", 11.3260, 46.4890),
            ("rentscher", 11.3680, 46.5020),
        ],
    ),
    "verona": (
        "northern_italy",
        [
            ("arena", 10.9944, 45.4389),
            ("san_zeno", 10.9790, 45.4420),
            ("borgo_trento", 10.9890, 45.4510),
            ("veronetta", 11.0070, 45.4410),
            ("borgo_roma", 10.9960, 45.4080),
        ],
    ),
    "wuerzburg": (
        "swabia_franconia",
        [
            ("residenz", 9.9390, 49.7928),
            ("mainviertel", 9.9240, 49.7920),
            ("sanderau", 9.9330, 49.7810),
            ("grombuehl", 9.9540, 49.8020),
            ("heidingsfeld", 9.9340, 49.7600),
        ],
    ),
}


def haversine_m(lon1: float, lat1: float, lon2: float, lat2: float) -> float:
    r = 6371000.0
    p1, p2 = math.radians(lat1), math.radians(lat2)
    dp = math.radians(lat2 - lat1)
    dl = math.radians(lon2 - lon1)
    a = math.sin(dp / 2) ** 2 + math.cos(p1) * math.cos(p2) * math.sin(dl / 2) ** 2
    return 2.0 * r * math.atan2(math.sqrt(a), math.sqrt(1.0 - a))


def tile_name(lon: float, lat: float) -> str:
    el = int(math.floor(lon / 5.0)) * 5
    nl = int(math.floor(lat / 5.0)) * 5
    return f"E{el}_N{nl}"


def tiles_for_points(pts: list[tuple[float, float]]) -> list[str]:
    return sorted({tile_name(lon, lat) for lon, lat in pts})


def format_lonlats(pts: list[tuple[float, float]], flags: dict[int, str] | None = None) -> str:
    parts = []
    for i, (lon, lat) in enumerate(pts):
        s = f"{lon:.5f},{lat:.5f}"
        if flags and i in flags:
            s += f",{flags[i]}"
        parts.append(s)
    return "|".join(parts)


def path_beeline(pts: list[tuple[float, float]]) -> int:
    if len(pts) < 2:
        return 0
    return int(round(sum(haversine_m(pts[i][0], pts[i][1], pts[i + 1][0], pts[i + 1][1]) for i in range(len(pts) - 1))))


def offset_point(lon: float, lat: float, dist_m: float, bearing_deg: float) -> tuple[float, float]:
    rad = math.radians(bearing_deg)
    dlat = (dist_m * math.cos(rad)) / 111320.0
    dlon = (dist_m * math.sin(rad)) / (111320.0 * math.cos(math.radians(lat)))
    return (round(lon + dlon, 5), round(lat + dlat, 5))


def interpolate_point(
    p1: tuple[float, float], p2: tuple[float, float], t: float
) -> tuple[float, float]:
    return (
        round(p1[0] + (p2[0] - p1[0]) * t, 5),
        round(p1[1] + (p2[1] - p1[1]) * t, 5),
    )


def format_shape(pts: list[tuple[float, float]], weight: float | str | None = None) -> str:
    parts = [f"{lon:.5f},{lat:.5f}" for lon, lat in pts]
    if weight is not None:
        parts.append(str(weight))
    return ",".join(parts)


def polygon_around(
    cx: float,
    cy: float,
    radius_m: float,
    n_vertices: int,
    rotation_deg: float = 0.0,
    weight: float | str | None = None,
) -> str:
    pts = [
        offset_point(cx, cy, radius_m, rotation_deg + (360.0 * i / n_vertices))
        for i in range(n_vertices)
    ]
    return format_shape(pts, weight)


def circle_chain(
    p1: tuple[float, float],
    p2: tuple[float, float],
    count: int,
    radius_m: int,
    weight: float | str | None = None,
    jitter_m: int = 0,
) -> str:
    """Place `count` circles along a corridor strictly between p1 and p2."""
    length = haversine_m(p1[0], p1[1], p2[0], p2[1])
    bearing = math.degrees(
        math.atan2(
            (p2[0] - p1[0]) * math.cos(math.radians((p1[1] + p2[1]) * 0.5)),
            p2[1] - p1[1],
        )
    )
    perp = bearing + 90.0
    parts: list[str] = []
    for i in range(count):
        t = (i + 1.0) / (count + 1.0)
        lon, lat = interpolate_point(p1, p2, t)
        if jitter_m:
            lon, lat = offset_point(lon, lat, jitter_m if i % 2 == 0 else -jitter_m, perp)
        # Ensure endpoint clearance even for very short corridors.
        if haversine_m(p1[0], p1[1], lon, lat) <= radius_m + 50:
            continue
        if haversine_m(p2[0], p2[1], lon, lat) <= radius_m + 50:
            continue
        piece = f"{lon:.5f},{lat:.5f},{radius_m}"
        if weight is not None:
            piece += f",{weight}"
        parts.append(piece)
    if not parts:
        # Guarantee at least one valid circle around the exact midpoint.
        mx, my = interpolate_point(p1, p2, 0.5)
        piece = f"{mx:.5f},{my:.5f},{radius_m}"
        if weight is not None:
            piece += f",{weight}"
        parts.append(piece)
    return "|".join(parts)


def tile_city_chain(tile: str, count: int, start_slug: str) -> list[tuple[float, float]]:
    """Real city chain of `count` PLACES strictly within one required tile."""
    start = PLACE_BY_SLUG[start_slug]
    if tile_name(start.lon, start.lat) != tile:
        raise ValueError(f"start {start_slug} is not in tile {tile}")
    pool = [
        p
        for p in PLACES
        if tile_name(p.lon, p.lat) == tile and p.slug != start_slug
    ]
    if len(pool) + 1 < count:
        raise ValueError(f"tile {tile} has insufficient places for {count} waypoints")
    chain = [start]
    used = {start_slug}
    while len(chain) < count:
        last = chain[-1]
        nxt = min(
            (p for p in pool if p.slug not in used),
            key=lambda p: (
                haversine_m(last.lon, last.lat, p.lon, p.lat),
                p.slug,
            ),
        )
        chain.append(nxt)
        used.add(nxt.slug)
    return [(p.lon, p.lat) for p in chain]


def stable_hash_int(seed: int, preset: str, route_id: str) -> int:
    """Deterministic 64-bit hash; never uses Python's randomized built-in hash()."""
    digest = hashlib.sha256(f"{seed}:{preset}:{route_id}".encode("utf-8")).digest()
    return int.from_bytes(digest[:8], "big")


def engine_mode_name(params: dict[str, str]) -> str:
    raw = params.get("engineMode", "0").strip()
    if raw == "4":
        return "roundtrip"
    if raw == "2":
        return "get_elev"
    if raw == "3":
        return "get_info"
    return "routing"


def route_features(params: dict[str, str], engine_mode: str) -> dict[str, Any]:
    overrides = {
        k[len("profile:") :]: v
        for k, v in params.items()
        if k.startswith("profile:") and len(k) > len("profile:")
    }
    timode_raw = params.get("timode")
    alt_raw = params.get("alternativeidx")
    return {
        "nogo": any(bool(params.get(k)) for k in ("nogos", "polygons", "polylines")),
        "roundtrip": engine_mode == "roundtrip",
        "alternative_index": int(alt_raw) if alt_raw is not None else None,
        "timode": int(timode_raw) if timode_raw is not None else None,
        "overrides": dict(sorted(overrides.items())),
        "point_query": engine_mode in ("get_elev", "get_info"),
    }


class SuiteBuilder:
    def __init__(self, seed: int = DEFAULT_SEED) -> None:
        self.seed = seed
        self.routes: list[dict[str, Any]] = []
        self.seen_sigs: set[tuple[str, str, tuple[tuple[str, str], ...]]] = set()
        self.seen_ids: set[str] = set()
        self.cat_counts: dict[str, int] = {}

    def add(
        self,
        category: str,
        slug: str,
        region: str,
        terrain: str,
        profile: str,
        pts: list[tuple[float, float]],
        params: dict[str, str] | None = None,
        extra_tags: list[str] | None = None,
        flags: dict[int, str] | None = None,
        beeline_override: int | None = None,
        expect_voice_hints: bool = False,
    ) -> bool:
        lonlats = format_lonlats(pts, flags)
        pdict = dict(params or {})
        pdict.setdefault("format", "geojson")
        sig = (lonlats, profile, tuple(sorted(pdict.items())))
        if sig in self.seen_sigs:
            return False
        self.seen_sigs.add(sig)

        idx = self.cat_counts.get(category, 0) + 1
        self.cat_counts[category] = idx
        rid = f"{category}_{idx:04d}_{slug}"
        while rid in self.seen_ids:
            idx += 1
            rid = f"{category}_{idx:04d}_{slug}"
        self.seen_ids.add(rid)

        tiles = tiles_for_points(pts)
        # Clean metadata tags that are recomputed strictly from the route geometry.
        recomputed_prefixes = ("tile:", "format:", "wpts:")
        recomputed_exact = {"cross_tile", "multi_tile", "seam_4tile"}
        tags = [
            t
            for t in (extra_tags or [])
            if not t.startswith(recomputed_prefixes) and t not in recomputed_exact
        ]
        for t in tiles:
            tags.append(f"tile:{t}")
        if len(tiles) >= 2:
            tags.append("cross_tile")
        if len(tiles) >= 3:
            tags.append("multi_tile")
        if len(tiles) >= 4:
            tags.append("seam_4tile")
        if profile in ("car-vario", "car-vario-nocost"):
            tags.append("kinematic")
        mode = engine_mode_name(pdict)
        fmt = pdict.get("format", "geojson").lower()
        pdict["format"] = fmt
        tags.append(f"format:{fmt}")
        tags.append(f"wpts:{len(pts)}")
        # deduplicate preserving order
        tags = list(dict.fromkeys(tags))

        expected: dict[str, Any] = {}
        if expect_voice_hints:
            expected["expect_voice_hints"] = True

        entry: dict[str, Any] = {
            "id": rid,
            "category": category,
            "region": region,
            "terrain": terrain,
            "profile": profile,
            "lonlats": lonlats,
            "params": pdict,
            "tags": tags,
            "waypoints": len(pts),
            "beeline_m": beeline_override if beeline_override is not None else path_beeline(pts),
            "tiles": tiles,
            "engine_mode": mode,
            "format": fmt,
            "presets": [],
            "features": route_features(pdict, mode),
        }
        if expected:
            entry["expected"] = expected
        self.routes.append(entry)
        return True


def build_suite(seed: int = DEFAULT_SEED) -> dict[str, Any]:
    rng = random.Random(seed)
    b = SuiteBuilder(seed=seed)

    # =========================================================================
    # 0. SAME-CORRIDOR MULTI-PROFILE MATRIX (12 corridors x 15 profiles = 180)
    # Built first so every matrix cell is guaranteed to survive signature dedup
    # instead of colliding with generic micro/short/medium tiers.
    # =========================================================================
    matrix_corridors: list[tuple[str, str, str, list[tuple[float, float]]]] = [
        ("frankfurt_hanau", "rhine_main", "flat", [(8.6821, 50.1109), (8.9169, 50.1328)]),
        ("munich_starnberg", "bavaria", "hilly", [(11.5755, 48.1372), (11.3404, 47.9972)]),
        ("zurich_winterthur", "swiss_alps", "hilly", [(8.5417, 47.3769), (8.7241, 47.4988)]),
        ("freiburg_titisee", "black_forest", "mountain", [(7.8421, 47.9990), (8.1558, 47.9022)]),
        ("cologne_bonn", "rhine_ruhr", "flat", [(6.9570, 50.9375), (7.0982, 50.7374)]),
        ("berlin_potsdam", "berlin_brandenburg", "flat", [(13.4050, 52.5200), (13.0645, 52.3906)]),
        ("hamburg_lueneburg", "north_germany", "flat", [(9.9937, 53.5511), (10.4115, 53.2464)]),
        ("heidelberg_mannheim", "swabia_franconia", "flat", [(8.6724, 49.3988), (8.4660, 49.4875)]),
        ("innsbruck_seefeld", "austrian_alps", "alpine", [(11.3928, 47.2692), (11.1890, 47.3292)]),
        ("bolzano_merano", "northern_italy", "alpine", [(11.3548, 46.4983), (11.1594, 46.6713)]),
        ("erfurt_weimar", "saxony_bohemia", "hilly", [(11.0299, 50.9848), (11.3235, 50.9795)]),
        ("wuerzburg_schweinfurt_seam", "swabia_franconia", "hilly", [(9.9534, 49.7913), (10.2217, 50.0492)]),
    ]
    for cname, reg, terrain, pts in matrix_corridors:
        for prof in ALL_PROFILES:
            added = b.add(
                "profile_matrix",
                f"{cname}_{prof.replace('-', '_')}",
                reg,
                terrain,
                prof,
                pts,
                extra_tags=[f"matrix:{cname}", terrain],
            )
            if not added:
                raise RuntimeError(f"profile_matrix cell dropped: {cname} / {prof}")

    # =========================================================================
    # 1. MICRO ROUTES (0.2 - 2.0 km) across 25 cities & all 15 profiles (~115)
    # =========================================================================
    micro_pairs: list[tuple[str, str, tuple[float, float], tuple[float, float], str]] = []
    for city, (region, pts) in CITY_POINTS.items():
        for i in range(len(pts)):
            for j in range(i + 1, len(pts)):
                n1, lon1, lat1 = pts[i]
                n2, lon2, lat2 = pts[j]
                d = haversine_m(lon1, lat1, lon2, lat2)
                if 250 <= d <= 2000:
                    micro_pairs.append((city, region, (lon1, lat1), (lon2, lat2), f"{city}_{n1}_{n2}"))
        # Also add crisp 400m-1400m downtown offsets from city landmarks
        for idx, (n1, lon1, lat1) in enumerate(pts[:5]):
            bearing = (idx * 73 + len(city) * 37 + 90) % 360
            dist = 450 + ((idx * 271) % 1050)
            p2 = offset_point(lon1, lat1, dist, bearing)
            micro_pairs.append((city, region, (lon1, lat1), p2, f"{city}_{n1}_hop{idx}"))

    rng.shuffle(micro_pairs)
    for k, (city, region, p1, p2, slug) in enumerate(micro_pairs[:115]):
        prof = ALL_PROFILES[k % len(ALL_PROFILES)]
        b.add("micro", f"{slug}_{prof.replace('-', '_')}", region, "urban", prof, [p1, p2], extra_tags=["urban", f"city:{city}"])

    # =========================================================================
    # 2. SHORT ROUTES (2.0 - 15.0 km) urban, suburban & foothill (~185)
    # =========================================================================
    short_pairs: list[tuple[str, str, str, tuple[float, float], tuple[float, float]]] = []
    for city, (region, pts) in CITY_POINTS.items():
        for i in range(len(pts)):
            for j in range(i + 1, len(pts)):
                n1, lon1, lat1 = pts[i]
                n2, lon2, lat2 = pts[j]
                d = haversine_m(lon1, lat1, lon2, lat2)
                if 2000 < d <= 15000:
                    short_pairs.append((f"{city}_{n1}_{n2}", region, "urban", (lon1, lat1), (lon2, lat2)))

    # Also short inter-town pairs from PLACES
    for i in range(len(PLACES)):
        for j in range(i + 1, len(PLACES)):
            a, c = PLACES[i], PLACES[j]
            d = haversine_m(a.lon, a.lat, c.lon, c.lat)
            if 3500 <= d <= 15000:
                short_pairs.append((f"{a.slug}_{c.slug}", a.region, a.terrain, (a.lon, a.lat), (c.lon, c.lat)))

    rng.shuffle(short_pairs)
    for k, (slug, region, terrain, p1, p2) in enumerate(short_pairs[:185]):
        prof = ALL_PROFILES[k % len(ALL_PROFILES)]
        b.add("short", f"{slug}_{prof.replace('-', '_')}", region, terrain, prof, [p1, p2], extra_tags=[terrain])

    # =========================================================================
    # 3. MEDIUM ROUTES (15 - 60 km) regional, hilly, mountain, alpine (~195)
    # =========================================================================
    med_pairs: list[tuple[Place, Place, float]] = []
    for i in range(len(PLACES)):
        for j in range(i + 1, len(PLACES)):
            a, c = PLACES[i], PLACES[j]
            d = haversine_m(a.lon, a.lat, c.lon, c.lat)
            if 15000 < d <= 60000:
                med_pairs.append((a, c, d))

    # Balance across regions so every region is well-represented
    rng.shuffle(med_pairs)
    region_cap: dict[str, int] = {}
    selected_med: list[tuple[Place, Place, float]] = []
    for a, c, d in med_pairs:
        if region_cap.get(a.region, 0) < 18:
            selected_med.append((a, c, d))
            region_cap[a.region] = region_cap.get(a.region, 0) + 1
        if len(selected_med) >= 195:
            break
    for a, c, d in med_pairs:
        if len(selected_med) >= 195:
            break
        if (a, c, d) not in selected_med:
            selected_med.append((a, c, d))

    for k, (a, c, d) in enumerate(selected_med):
        if a.terrain == "alpine" or c.terrain == "alpine":
            profs = [
                "trekking",
                "fastbike",
                "mtb",
                "gravel",
                "car-vario",
                "car-vario-nocost",
                "hiking-mountain",
                "moped",
                "tretvieh",
                "vibepacking",
            ]
            prof = profs[k % len(profs)]
        elif d > 38000:
            # Avoid super slow hiking-mountain on 45-60km routes
            prof = ROAD_LONG_PROFILES[k % len(ROAD_LONG_PROFILES)]
        else:
            prof = ALL_PROFILES[k % len(ALL_PROFILES)]
        terrain = "alpine" if "alpine" in (a.terrain, c.terrain) else (
            "mountain" if "mountain" in (a.terrain, c.terrain) else (
                "hilly" if "hilly" in (a.terrain, c.terrain) else a.terrain
            )
        )
        reg = a.region if a.region == c.region else "cross_region"
        b.add(
            "medium",
            f"{a.slug}_{c.slug}_{prof.replace('-', '_')}",
            reg,
            terrain,
            prof,
            [(a.lon, a.lat), (c.lon, c.lat)],
            extra_tags=[terrain],
        )

    # =========================================================================
    # 4. LONG ROUTES (60 - 200 km) including cross-tile & alpine passes (~135)
    # =========================================================================
    curated_long: list[tuple[str, str, str, str]] = [
        # Alpine pass classics
        ("munich", "innsbruck", "trekking", "alpine_pass"),
        ("zurich", "interlaken", "trekking", "alpine_pass"),
        ("zurich", "lugano", "car-vario", "alpine_pass"),
        ("innsbruck", "bolzano", "fastbike", "alpine_pass"),
        ("innsbruck", "bolzano", "car-vario", "alpine_pass"),
        ("chur", "st_moritz", "fastbike", "alpine_pass"),
        ("chur", "bellinzona", "trekking", "alpine_pass"),
        ("andermatt", "lugano", "fastbike", "alpine_pass"),
        ("garmisch", "innsbruck", "mtb", "alpine_pass"),
        ("salzburg", "zell_am_see", "trekking", "alpine_pass"),
        ("salzburg", "villach", "car-vario", "alpine_pass"),
        ("bolzano", "cortina", "fastbike", "alpine_pass"),
        ("bolzano", "verona", "fastbike", "alpine_pass"),
        ("trento", "milan", "car-vario-nocost", "alpine_pass"),
        ("bern", "brig", "trekking", "alpine_pass"),
        ("lausanne", "sion", "fastbike", "alpine_pass"),
        ("como", "st_moritz", "fastbike", "alpine_pass"),
        ("bregenz", "innsbruck", "car-vario", "alpine_pass"),
        ("fuessen", "imst", "gravel", "alpine_pass"),
        ("lienz", "klagenfurt", "trekking", "alpine_pass"),
        # Cross-tile seams (E5<->E10, N45<->N50, and 4-tile diagonal)
        ("frankfurt", "nuremberg", "car-vario", "seam_4tile"),
        ("frankfurt", "wuerzburg", "fastbike", "seam_n50"),
        ("frankfurt", "cologne", "fastbike", "rhine_corridor"),
        ("frankfurt", "stuttgart", "car-vario", "seam_n50"),
        ("frankfurt", "kassel", "trekking", "north_south"),
        ("wuerzburg", "erfurt", "fastbike", "seam_4tile"),
        ("nuremberg", "regensburg", "trekking", "bavaria"),
        ("nuremberg", "munich", "car-vario", "bavaria"),
        ("nuremberg", "stuttgart", "fastbike", "seam_e10"),
        ("bamberg", "leipzig", "car-vario", "seam_n50"),
        ("hannover", "hamburg", "fastbike", "seam_e10"),
        ("hannover", "berlin", "car-vario", "seam_e10"),
        ("hannover", "bremen", "trekking", "north_flat"),
        ("hannover", "kassel", "gravel", "uplands"),
        ("hamburg", "kiel", "trekking", "seam_e10"),
        ("hamburg", "luebeck", "fastbike", "seam_e10"),
        ("hamburg", "bremen", "vm-forum-velomobil-schnell", "north_flat"),
        ("berlin", "leipzig", "fastbike", "east_flat"),
        ("berlin", "dresden", "car-vario", "east_flat"),
        ("berlin", "magdeburg", "trekking", "east_flat"),
        ("dresden", "prague", "fastbike", "elbe_bohemia"),
        ("dresden", "leipzig", "vm-forum-liegerad-schnell", "saxony"),
        ("leipzig", "erfurt", "trekking", "thuringia"),
        ("cologne", "aachen", "trekking", "west"),
        ("cologne", "muenster", "fastbike", "rhine_ruhr"),
        ("cologne", "koblenz", "trekking", "rhine_valley"),
        ("cologne", "eindhoven", "fastbike", "cross_border"),
        ("utrecht", "arnhem", "vm-forum-velomobil-schnell", "benelux_flat"),
        ("utrecht", "groningen", "fastbike", "benelux_flat"),
        ("liege", "luxembourg", "gravel", "ardennes"),
        ("basel", "strasbourg", "fastbike", "upper_rhine"),
        ("basel", "zurich", "trekking", "swiss_plateau"),
        ("basel", "bern", "fastbike", "jura"),
        ("strasbourg", "karlsruhe", "trekking", "upper_rhine"),
        ("strasbourg", "nancy", "car-vario", "vosges"),
        ("stuttgart", "ulm", "trekking", "swabian_jura"),
        ("stuttgart", "konstanz", "fastbike", "swabia"),
        ("stuttgart", "freiburg", "car-vario", "black_forest"),
        ("freiburg", "konstanz", "gravel", "black_forest"),
        ("munich", "salzburg", "fastbike", "bavaria_austria"),
        ("munich", "passau", "trekking", "danube_inn"),
        ("munich", "ulm", "vm-forum-velomobil-schnell", "bavaria_swabia"),
        ("munich", "regensburg", "fastbike", "bavaria"),
        ("milan", "verona", "car-vario", "po_valley"),
        ("milan", "turin", "car-vario-nocost", "po_valley"),
        ("milan", "lugano", "fastbike", "lombardy_ticino"),
        ("verona", "mestre", "trekking", "veneto_flat"),
        ("padua", "udine", "fastbike", "veneto_flat"),
        ("prague", "plzen", "trekking", "bohemia"),
        ("prague", "karlovy_vary", "car-vario", "bohemia"),
        # Custom ultra-distance profiles on long corridors
        ("frankfurt", "stuttgart", "tretvieh", "seam_n50"),
        ("frankfurt", "nuremberg", "tretvieh", "seam_4tile"),
        ("wuerzburg", "erfurt", "tretvieh", "seam_4tile"),
        ("hamburg", "hannover", "tretvieh", "north_south"),
        ("munich", "salzburg", "tretvieh", "alpine_pass"),
        ("freiburg", "titisee", "vibepacking", "black_forest"),
        ("munich", "garmisch", "vibepacking", "alpine_pass"),
        ("innsbruck", "bolzano", "vibepacking", "alpine_pass"),
        ("goslar", "wernigerode", "vibepacking", "harz_central"),
        ("leipzig", "dresden", "vibepacking", "saxony"),
        ("frankfurt", "heidelberg", "vibepacking", "bergstrasse"),
    ]
    for s1, s2, prof, tag in curated_long:
        a, c = PLACE_BY_SLUG[s1], PLACE_BY_SLUG[s2]
        terrain = "alpine" if "alpine" in (a.terrain, c.terrain) else (
            "mountain" if "mountain" in (a.terrain, c.terrain) else "mixed"
        )
        b.add(
            "long",
            f"{s1}_{s2}_{prof.replace('-', '_')}",
            "cross_region" if a.region != c.region else a.region,
            terrain,
            prof,
            [(a.lon, a.lat), (c.lon, c.lat)],
            extra_tags=[tag, terrain],
        )

    # Fill remaining long routes with diverse 65-190km pairs across all tiles & profiles
    long_candidates: list[tuple[Place, Place, float]] = []
    for i in range(len(PLACES)):
        for j in range(i + 1, len(PLACES)):
            a, c = PLACES[i], PLACES[j]
            d = haversine_m(a.lon, a.lat, c.lon, c.lat)
            if 65000 <= d <= 185000:
                long_candidates.append((a, c, d))
    rng.shuffle(long_candidates)
    k = 0
    for a, c, d in long_candidates:
        if b.cat_counts.get("long", 0) >= 135:
            break
        prof = ROAD_LONG_PROFILES[k % len(ROAD_LONG_PROFILES)]
        if prof in ("vm-forum-velomobil-schnell", "vm-forum-liegerad-schnell") and d > 145000:
            prof = "trekking"
        k += 1
        terrain = "alpine" if "alpine" in (a.terrain, c.terrain) else "mixed"
        b.add(
            "long",
            f"{a.slug}_{c.slug}_{prof.replace('-', '_')}",
            "cross_region" if a.region != c.region else a.region,
            terrain,
            prof,
            [(a.lon, a.lat), (c.lon, c.lat)],
            extra_tags=[terrain],
        )

    # =========================================================================
    # 5. ULTRA LONG ROUTES (200 - 600 km) cross-country & 4-tile (~45)
    # =========================================================================
    curated_ultra: list[tuple[str, str, str]] = [
        ("hamburg", "berlin", "fastbike"),
        ("hamburg", "berlin", "car-vario"),
        ("hamburg", "cologne", "car-vario"),
        ("hamburg", "frankfurt", "car-vario"),
        ("hamburg", "leipzig", "fastbike"),
        ("berlin", "munich", "car-vario"),
        ("berlin", "prague", "fastbike"),
        ("berlin", "frankfurt", "car-vario-nocost"),
        ("berlin", "rostock", "trekking"),
        ("berlin", "hannover", "trekking"),
        ("cologne", "munich", "car-vario"),
        ("cologne", "stuttgart", "car-vario-nocost"),
        ("cologne", "basel", "car-vario"),
        ("cologne", "hannover", "vm-forum-velomobil-schnell"),
        ("frankfurt", "nuremberg", "fastbike"),
        ("frankfurt", "munich", "car-vario"),
        ("frankfurt", "basel", "trekking"),
        ("frankfurt", "zurich", "car-vario"),
        ("frankfurt", "berlin", "car-vario"),
        ("frankfurt", "prague", "car-vario"),
        ("cologne", "utrecht", "fastbike"),
        ("frankfurt", "strasbourg", "trekking"),
        ("munich", "zurich", "fastbike"),
        ("munich", "verona", "car-vario"),
        ("munich", "mestre", "car-vario"),
        ("munich", "prague", "fastbike"),
        ("munich", "stuttgart", "trekking"),
        ("munich", "dresden", "car-vario-nocost"),
        ("zurich", "milan", "car-vario"),
        ("zurich", "milan", "fastbike"),
        ("zurich", "innsbruck", "trekking"),
        ("zurich", "geneva", "fastbike"),
        ("zurich", "stuttgart", "trekking"),
        ("stuttgart", "innsbruck", "fastbike"),
        ("stuttgart", "milan", "car-vario"),
        ("basel", "milan", "car-vario"),
        ("basel", "munich", "fastbike"),
        ("strasbourg", "munich", "car-vario"),
        ("dresden", "munich", "car-vario"),
        ("dresden", "nuremberg", "fastbike"),
        ("hannover", "nuremberg", "car-vario"),
        ("bremen", "cologne", "fastbike"),
        ("kiel", "berlin", "fastbike"),
        ("utrecht", "luxembourg", "fastbike"),
        ("turin", "mestre", "car-vario"),
        # Custom ultra-distance profiles (220-360 km corridors well within 60s timeout)
        ("frankfurt", "basel", "tretvieh"),
        ("munich", "zurich", "tretvieh"),
        ("dresden", "nuremberg", "tretvieh"),
        ("bremen", "cologne", "tretvieh"),
        ("bremen", "cologne", "vibepacking"),
        ("basel", "munich", "vibepacking"),
        ("stuttgart", "innsbruck", "vibepacking"),
        ("zurich", "frankfurt", "vibepacking"),
    ]
    for s1, s2, prof in curated_ultra:
        a, c = PLACE_BY_SLUG[s1], PLACE_BY_SLUG[s2]
        dist = haversine_m(a.lon, a.lat, c.lon, c.lat)
        if not (200000 <= dist <= 600000):
            continue
        tiles = tiles_for_points([(a.lon, a.lat), (c.lon, c.lat)])
        if a.region == c.region:
            region = a.region
        elif len(tiles) >= 3:
            region = "cross_tile"
        else:
            region = "cross_region"
        if "alpine" in (a.terrain, c.terrain):
            terrain = "alpine"
        elif "mountain" in (a.terrain, c.terrain):
            terrain = "mountain"
        elif a.terrain == c.terrain:
            terrain = a.terrain
        else:
            terrain = "mixed"
        b.add(
            "ultra",
            f"{s1}_{s2}_{prof.replace('-', '_')}",
            region,
            terrain,
            prof,
            [(a.lon, a.lat), (c.lon, c.lat)],
            extra_tags=["ultra_long", f"tier:ultra"],
        )

    # =========================================================================
    # 6. MULTI-STEP ROUTES (3 to 20 waypoints, loops, direct legs, meeting) (~170)
    # =========================================================================
    # 6a. 3-waypoint via routes (~40)
    via3_specs: list[tuple[str, list[str], str]] = [
        ("rhine_main_3pt", ["frankfurt", "offenbach", "hanau"], "trekking"),
        ("rhine_main_west_3pt", ["frankfurt", "ruesselsheim", "mainz"], "fastbike"),
        ("taunus_3pt", ["frankfurt", "bad_homburg", "wiesbaden"], "gravel"),
        ("bergstrasse_3pt", ["darmstadt", "heidelberg", "mannheim"], "trekking"),
        ("rhine_ruhr_3pt", ["cologne", "duesseldorf", "duisburg"], "fastbike"),
        ("ruhr_east_3pt", ["duisburg", "essen", "dortmund"], "trekking"),
        ("mosel_3pt", ["trier", "cochem", "koblenz"], "trekking"),
        ("benelux_3pt", ["utrecht", "arnhem", "nijmegen"], "vm-forum-velomobil-schnell"),
        ("north_sea_3pt", ["bremen", "oldenburg", "osnabrueck"], "fastbike"),
        ("hanse_3pt", ["hamburg", "luebeck", "kiel"], "trekking"),
        ("brandenburg_3pt", ["berlin", "potsdam", "brandenburg"], "gravel"),
        ("saxony_3pt", ["leipzig", "meissen", "dresden"], "fastbike"),
        ("thuringia_3pt", ["erfurt", "weimar", "jena"], "trekking"),
        ("harz_3pt", ["goslar", "bad_harzburg", "wernigerode"], "mtb"),
        ("harz_hike_3pt", ["goslar", "clausthal", "braunlage"], "hiking-mountain"),
        ("franconia_3pt", ["wuerzburg", "bamberg", "nuremberg"], "fastbike"),
        ("swabia_3pt", ["stuttgart", "tuebingen", "reutlingen"], "trekking"),
        ("black_forest_3pt", ["freiburg", "titisee", "donaueschingen"], "mtb"),
        ("alsace_wine_3pt", ["strasbourg", "colmar", "mulhouse"], "trekking"),
        ("bavaria_lakes_3pt", ["munich", "starnberg", "bad_toelz"], "fastbike"),
        ("bavaria_alps_3pt", ["garmisch", "mittenwald", "innsbruck"], "gravel"),
        ("swiss_plateau_3pt", ["zurich", "zug", "lucerne"], "trekking"),
        ("berner_oberland_3pt", ["bern", "thun", "interlaken"], "fastbike"),
        ("graubuenden_3pt", ["chur", "davos", "st_moritz"], "fastbike"),
        ("ticino_3pt", ["bellinzona", "locarno", "lugano"], "trekking"),
        ("tirol_3pt", ["innsbruck", "kufstein", "rosenheim"], "car-vario"),
        ("salzkammer_3pt", ["salzburg", "berchtesgaden", "zell_am_see"], "car-vario"),
        ("south_tyrol_3pt", ["bressanone", "bolzano", "merano"], "trekking"),
        ("adige_3pt", ["bolzano", "trento", "rovereto"], "fastbike"),
        ("lombardy_3pt", ["milan", "bergamo", "brescia"], "car-vario"),
        ("veneto_3pt", ["verona", "vicenza", "padua"], "trekking"),
        ("lake_como_3pt", ["como", "lecco", "bergamo"], "fastbike"),
        ("bohemia_3pt", ["prague", "usti", "dresden"], "car-vario"),
        ("danube_3pt", ["ingolstadt", "regensburg", "passau"], "trekking"),
        ("bodensee_3pt", ["konstanz", "lindau", "bregenz"], "skating"),
        ("carinthia_3pt", ["lienz", "villach", "klagenfurt"], "moped"),
        ("saale_3pt", ["halle", "dessau", "wittenberg"], "trekking"),
        ("westphalia_3pt", ["muenster", "bielefeld", "paderborn"], "fastbike"),
        ("neckar_3pt", ["heidelberg", "heilbronn", "stuttgart"], "trekking"),
        ("vogesen_3pt", ["colmar", "gerardmer", "nancy"], "car-vario"),
    ]
    for slug, slugs, prof in via3_specs:
        pts = [(PLACE_BY_SLUG[s].lon, PLACE_BY_SLUG[s].lat) for s in slugs]
        b.add("multi_step", slug, PLACE_BY_SLUG[slugs[0]].region, "mixed", prof, pts, extra_tags=["via_3pts"])

    # 6b. 4- to 5-waypoint touring chains (~45)
    via45_specs: list[tuple[str, list[str], str]] = [
        ("rhine_main_5pt", ["wiesbaden", "mainz", "ruesselsheim", "frankfurt", "hanau"], "trekking"),
        ("rhine_gorge_5pt", ["mainz", "ruedesheim", "koblenz", "bonn", "cologne"], "fastbike"),
        ("rhine_ruhr_5pt", ["bonn", "cologne", "duesseldorf", "essen", "dortmund"], "car-vario"),
        ("benelux_5pt", ["utrecht", "arnhem", "nijmegen", "eindhoven", "maastricht"], "trekking"),
        ("north_de_5pt", ["bremen", "hamburg", "lueneburg", "celle", "hannover"], "fastbike"),
        ("baltic_4pt", ["kiel", "luebeck", "schwerin", "rostock"], "trekking"),
        ("berlin_ring_5pt", ["berlin", "oranienburg", "neuruppin", "brandenburg", "potsdam"], "gravel"),
        ("saxony_5pt", ["halle", "leipzig", "meissen", "dresden", "pirna"], "trekking"),
        ("thuringia_5pt", ["eisenach", "erfurt", "weimar", "jena", "gera"], "fastbike"),
        ("harz_loop_5pt", ["goslar", "bad_harzburg", "wernigerode", "braunlage", "clausthal"], "mtb"),
        ("franconia_5pt", ["aschaffenburg", "wuerzburg", "schweinfurt", "bamberg", "bayreuth"], "trekking"),
        ("franconia_south_4pt", ["bamberg", "erlangen", "nuremberg", "regensburg"], "fastbike"),
        ("swabia_5pt", ["karlsruhe", "stuttgart", "tuebingen", "reutlingen", "ulm"], "trekking"),
        ("black_forest_5pt", ["baden_baden", "offenburg", "triberg", "titisee", "freiburg"], "gravel"),
        ("upper_rhine_5pt", ["basel", "loerrach", "freiburg", "offenburg", "strasbourg"], "fastbike"),
        ("alsace_jura_4pt", ["strasbourg", "colmar", "mulhouse", "belfort"], "trekking"),
        ("bavaria_south_5pt", ["augsburg", "munich", "starnberg", "bad_toelz", "tegernsee"], "fastbike"),
        ("allgaeu_4pt", ["ulm", "kempten", "oberstdorf", "fuessen"], "gravel"),
        ("swiss_north_5pt", ["basel", "zurich", "winterthur", "st_gallen", "bregenz"], "trekking"),
        ("swiss_heart_5pt", ["zurich", "zug", "lucerne", "interlaken", "bern"], "fastbike"),
        ("swiss_west_4pt", ["geneva", "lausanne", "fribourg", "bern"], "trekking"),
        ("alpine_east_5pt", ["garmisch", "seefeld", "innsbruck", "kufstein", "salzburg"], "car-vario"),
        ("tyrol_dolomites_5pt", ["innsbruck", "bressanone", "bolzano", "trento", "verona"], "fastbike"),
        ("po_valley_5pt", ["turin", "novara", "milan", "brescia", "verona"], "car-vario"),
        ("veneto_5pt", ["verona", "vicenza", "padua", "mestre", "treviso"], "trekking"),
        ("lombardy_alps_4pt", ["milan", "como", "lecco", "sondrio"], "fastbike"),
        ("rhone_valais_4pt", ["lausanne", "sion", "visp", "brig"], "trekking"),
        ("bodensee_4pt", ["schaffhausen", "konstanz", "lindau", "bregenz"], "trekking"),
        ("hesse_4pt", ["darmstadt", "frankfurt", "giessen", "marburg"], "fastbike"),
        ("mittelrhein_4pt", ["trier", "koblenz", "limburg", "wiesbaden"], "gravel"),
        ("niedersachsen_4pt", ["osnabrueck", "hannover", "braunschweig", "wolfsburg"], "vm-forum-velomobil-schnell"),
        ("anhalt_4pt", ["magdeburg", "dessau", "wittenberg", "potsdam"], "trekking"),
        ("erzgebirge_4pt", ["chemnitz", "zwickau", "karlovy_vary", "plzen"], "car-vario"),
        ("bohemia_4pt", ["dresden", "pirna", "usti", "prague"], "fastbike"),
        ("inn_valley_4pt", ["landeck", "imst", "innsbruck", "mayrhofen"], "mtb"),
        ("carinthia_4pt", ["zell_am_see", "lienz", "villach", "klagenfurt"], "car-vario-nocost"),
        ("friuli_4pt", ["belluno", "treviso", "udine", "villach"], "car-vario"),
        ("neckar_tauber_4pt", ["heilbronn", "rothenburg", "wuerzburg", "bamberg"], "trekking"),
        ("mosel_lux_4pt", ["metz", "luxembourg", "trier", "cochem"], "fastbike"),
        ("vogesen_4pt", ["nancy", "gerardmer", "colmar", "basel"], "gravel"),
    ]
    for slug, slugs, prof in via45_specs:
        pts = [(PLACE_BY_SLUG[s].lon, PLACE_BY_SLUG[s].lat) for s in slugs]
        b.add("multi_step", slug, PLACE_BY_SLUG[slugs[0]].region, "mixed", prof, pts, extra_tags=[f"via_{len(slugs)}pts"])

    # Also add urban 4-5 waypoint neighborhood tours across 10 cities!
    for idx, city in enumerate(["frankfurt", "munich", "berlin", "hamburg", "cologne", "zurich", "stuttgart", "leipzig", "prague", "milan"]):
        region, cpts = CITY_POINTS[city]
        pts = [(lon, lat) for _, lon, lat in cpts[:5]]
        prof = ["trekking", "skating", "hiking-mountain", "fastbike", "moped"][idx % 5]
        b.add("multi_step", f"city_tour5_{city}", region, "urban", prof, pts, extra_tags=["urban_tour", "via_5pts"])

    # 6c. 6- to 10-waypoint multi-stage tours (~40)
    via610_specs: list[tuple[str, list[str], str]] = [
        ("grand_rhine_7pt", ["basel", "freiburg", "strasbourg", "karlsruhe", "mannheim", "mainz", "koblenz"], "fastbike"),
        ("grand_rhine_north_6pt", ["mainz", "koblenz", "bonn", "cologne", "duesseldorf", "duisburg"], "trekking"),
        ("bavaria_circle_7pt", ["munich", "starnberg", "garmisch", "mittenwald", "bad_toelz", "tegernsee", "rosenheim"], "trekking"),
        ("swiss_grand_7pt", ["basel", "bern", "thun", "interlaken", "lucerne", "zug", "zurich"], "fastbike"),
        ("franconia_7pt", ["frankfurt", "aschaffenburg", "wuerzburg", "rothenburg", "nuremberg", "erlangen", "bamberg"], "trekking"),
        ("saxony_thuringia_7pt", ["erfurt", "weimar", "jena", "gera", "leipzig", "meissen", "dresden"], "fastbike"),
        ("north_de_7pt", ["oldenburg", "bremen", "hamburg", "luebeck", "kiel", "lueneburg", "hannover"], "car-vario"),
        ("alps_cross_7pt", ["munich", "garmisch", "seefeld", "innsbruck", "bressanone", "bolzano", "trento"], "fastbike"),
        ("italy_north_7pt", ["turin", "novara", "milan", "bergamo", "brescia", "verona", "padua"], "car-vario"),
        ("black_forest_6pt", ["karlsruhe", "baden_baden", "offenburg", "triberg", "titisee", "freiburg"], "gravel"),
        ("harz_6pt", ["goettingen", "clausthal", "goslar", "bad_harzburg", "wernigerode", "quedlinburg"], "mtb"),
        ("benelux_6pt", ["groningen", "zwolle", "arnhem", "utrecht", "eindhoven", "maastricht"], "fastbike"),
        ("austria_alps_6pt", ["bregenz", "feldkirch", "landeck", "imst", "innsbruck", "kufstein"], "car-vario"),
        ("berlin_saxony_6pt", ["berlin", "potsdam", "wittenberg", "dessau", "halle", "leipzig"], "trekking"),
        ("swabia_bodensee_6pt", ["heidelberg", "heilbronn", "stuttgart", "tuebingen", "singen", "konstanz"], "trekking"),
        ("dolomites_veneto_6pt", ["bressanone", "cortina", "belluno", "treviso", "mestre", "padua"], "fastbike"),
        ("alsace_lorraine_6pt", ["luxembourg", "metz", "nancy", "strasbourg", "colmar", "basel"], "car-vario"),
        ("hesse_westphalia_6pt", ["frankfurt", "giessen", "marburg", "kassel", "paderborn", "bielefeld"], "fastbike"),
        ("bohemia_bavaria_6pt", ["prague", "plzen", "regensburg", "ingolstadt", "augsburg", "munich"], "car-vario"),
        ("swiss_alps_6pt", ["zurich", "chur", "davos", "st_moritz", "bellinzona", "lugano"], "car-vario"),
    ]
    for slug, slugs, prof in via610_specs:
        pts = [(PLACE_BY_SLUG[s].lon, PLACE_BY_SLUG[s].lat) for s in slugs]
        b.add("multi_step", slug, "cross_region", "mixed", prof, pts, extra_tags=[f"via_{len(slugs)}pts"])

    # Urban 6- to 10-waypoint city tours (fast & great for multi-leg benchmarking!)
    for idx, (city, (region, cpts)) in enumerate(CITY_POINTS.items()):
        if len(cpts) >= 6:
            n = min(len(cpts), 6 + (idx % 5))
            pts = [(lon, lat) for _, lon, lat in cpts[:n]]
            prof = ALL_PROFILES[(idx * 3) % len(ALL_PROFILES)]
            b.add("multi_step", f"urban_{n}pt_{city}", region, "urban", prof, pts, extra_tags=["urban_tour", f"via_{n}pts"])

    # 6d. 12- to 20-waypoint dense checkpoint / GPX-style tours (~20)
    dense_cities = [
        ("frankfurt", "trekking"),
        ("frankfurt", "fastbike"),
        ("munich", "trekking"),
        ("munich", "car-vario"),
        ("berlin", "trekking"),
        ("berlin", "fastbike"),
        ("berlin", "skating"),
        ("hamburg", "trekking"),
        ("cologne", "gravel"),
        ("zurich", "trekking"),
        ("stuttgart", "mtb"),
        ("prague", "hiking-mountain"),
        ("milan", "moped"),
        ("basel", "trekking"),
        ("strasbourg", "skating"),
        ("freiburg", "mtb"),
        ("innsbruck", "trekking"),
        ("salzburg", "fastbike"),
        ("leipzig", "trekking"),
        ("dresden", "fastbike"),
    ]
    for idx, (city, prof) in enumerate(dense_cities):
        region, cpts = CITY_POINTS[city]
        # Build 12..20 waypoints by chaining city landmarks + interpolated real offsets along the loop
        base_pts = [(lon, lat) for _, lon, lat in cpts]
        target_n = 12 + (idx % 9)  # 12 to 20 waypoints
        dense_pts: list[tuple[float, float]] = []
        for i in range(len(base_pts)):
            dense_pts.append(base_pts[i])
            if len(dense_pts) < target_n and i + 1 < len(base_pts):
                mid = (
                    round((base_pts[i][0] + base_pts[i + 1][0]) * 0.5, 5),
                    round((base_pts[i][1] + base_pts[i + 1][1]) * 0.5, 5),
                )
                dense_pts.append(mid)
        while len(dense_pts) < target_n:
            last = dense_pts[-1]
            dense_pts.append(offset_point(last[0], last[1], 600, (len(dense_pts) * 47) % 360))
        dense_pts = dense_pts[:target_n]
        b.add(
            "multi_step",
            f"dense_{target_n}pt_{city}_{prof.replace('-', '_')}",
            region,
            "urban",
            prof,
            dense_pts,
            extra_tags=["dense_waypoints", f"via_{target_n}pts"],
        )

    # 6e. Direct beeline legs (`straight` & `,d` flag), meeting points (`,m`), and manual loops (~24)
    direct_cases = [
        ("direct_straight_frankfurt", "rhine_main", "trekking", [(8.6821, 50.1109), (8.6650, 50.1140), (8.6512, 50.1155)], {"straight": "0"}, None),
        ("direct_straight_mid_munich", "bavaria", "fastbike", [(11.5755, 48.1372), (11.5583, 48.1402), (11.5340, 48.1520), (11.5518, 48.1755)], {"straight": "1"}, None),
        ("direct_straight_multi_berlin", "berlin_brandenburg", "trekking", [(13.4132, 52.5219), (13.3777, 52.5163), (13.3440, 52.5280), (13.3040, 52.5165)], {"straight": "0,2"}, None),
        ("direct_flag_zurich", "swiss_alps", "trekking", [(8.5417, 47.3769), (8.5450, 47.3667), (8.5310, 47.3640)], {}, {0: "d"}),
        ("direct_flag_hamburg", "north_germany", "gravel", [(9.9924, 53.5503), (9.9630, 53.5520), (9.9350, 53.5520)], {}, {1: "d"}),
        ("direct_flag_bodensee_ferry", "black_forest", "trekking", [(9.1732, 47.6779), (9.4800, 47.6500), (9.6843, 47.5461)], {}, {0: "d"}),
        ("direct_flag_car_cologne", "rhine_ruhr", "car-vario", [(6.9570, 50.9375), (6.9740, 50.9370), (7.0040, 50.9620)], {}, {0: "d"}),
        ("direct_flag_hike_freiburg", "black_forest", "hiking-mountain", [(7.8529, 47.9955), (7.8610, 48.0080), (7.8930, 47.9860)], {}, {1: "d"}),
        ("meeting_pt_frankfurt", "rhine_main", "trekking", [(8.6821, 50.1109), (8.6650, 50.1200), (8.6512, 50.1155)], {}, {1: "m"}),
        ("meeting_pt_munich", "bavaria", "fastbike", [(11.5755, 48.1372), (11.5860, 48.1620), (11.6130, 48.1510)], {}, {1: "m"}),
        ("meeting_pt_berlin", "berlin_brandenburg", "gravel", [(13.4132, 52.5219), (13.4030, 52.4990), (13.3560, 52.4840)], {}, {1: "m"}),
        ("meeting_pt_stuttgart", "swabia_franconia", "car-vario", [(9.1829, 48.7758), (9.2050, 48.7840), (9.2170, 48.8050)], {}, {1: "m"}),
    ]
    for slug, reg, prof, pts, params, flags in direct_cases:
        tag = "direct_leg" if "direct" in slug else "meeting_point"
        b.add("multi_step", slug, reg, "urban", prof, pts, params=params, flags=flags, extra_tags=[tag])

    # Manual closed loops (start == end via 3-4 checkpoints)
    loop_cities = ["frankfurt", "munich", "berlin", "hamburg", "cologne", "zurich", "basel", "freiburg", "innsbruck", "utrecht", "prague", "milan"]
    for idx, city in enumerate(loop_cities):
        region, cpts = CITY_POINTS[city]
        pts = [(cpts[0][1], cpts[0][2]), (cpts[1][1], cpts[1][2]), (cpts[2][1], cpts[2][2]), (cpts[3][1], cpts[3][2]), (cpts[0][1], cpts[0][2])]
        prof = ALL_PROFILES[idx % len(ALL_PROFILES)]
        b.add("multi_step", f"manual_loop_{city}", region, "urban", prof, pts, extra_tags=["closed_loop"])

    # 6f. 10-, 11-, 24-, and 32-waypoint real-city corridors within each tile
    tile_hubs = {
        "E5_N45": "freiburg",
        "E5_N50": "frankfurt",
        "E10_N45": "munich",
        "E10_N50": "berlin",
    }
    chain_profiles = ["tretvieh", "vibepacking", "trekking", "fastbike"]
    for t_idx, (tile, hub) in enumerate(tile_hubs.items()):
        for n_idx, n_wpts in enumerate((10, 11, 24, 32)):
            pts = tile_city_chain(tile, n_wpts, hub)
            prof = chain_profiles[(t_idx + n_idx) % len(chain_profiles)]
            b.add(
                "multi_step",
                f"real_city_chain_{n_wpts}pt_{tile.lower()}_{prof.replace('-', '_')}",
                PLACE_BY_SLUG[hub].region,
                "mixed",
                prof,
                pts,
                extra_tags=["real_city_corridor", f"via_{n_wpts}pts"],
            )

    # 6g. Multi-step + nogo combinations
    ms_nogo_specs: list[tuple[str, str, str, list[tuple[float, float]]]] = [
        (
            "ms_nogo_frankfurt_wuerzburg",
            "rhine_main",
            "tretvieh",
            [(8.6821, 50.1109), (8.9169, 50.1328), (9.1521, 49.9770), (9.9534, 49.7913)],
        ),
        (
            "ms_nogo_cologne_dortmund",
            "rhine_ruhr",
            "vibepacking",
            [(6.9570, 50.9375), (6.7735, 51.2277), (7.0116, 51.4556), (7.4653, 51.5136)],
        ),
        (
            "ms_nogo_stuttgart_ulm",
            "swabia_franconia",
            "trekking",
            [(9.1829, 48.7758), (9.2165, 49.1427), (9.9876, 48.4011), (10.8978, 48.3705)],
        ),
        (
            "ms_nogo_berlin_leipzig",
            "berlin_brandenburg",
            "gravel",
            [(13.4050, 52.5200), (13.0645, 52.3906), (12.5631, 52.4125), (12.3731, 51.3397)],
        ),
    ]
    for slug, reg, prof, pts in ms_nogo_specs:
        mid1 = interpolate_point(pts[0], pts[1], 0.5)
        mid2 = interpolate_point(pts[-2], pts[-1], 0.5)
        b.add(
            "multi_step",
            slug,
            reg,
            "mixed",
            prof,
            pts,
            params={
                "nogos": f"{mid1[0]:.5f},{mid1[1]:.5f},250,10",
                "polygons": polygon_around(mid2[0], mid2[1], 220, 8, 15, 25),
            },
            extra_tags=["multi_step_nogo", "nogo_combo"],
        )

    # 6h. Multi-step GPX / KML / CSV exports
    ms_fmt_specs = [
        ("gpx", "tretvieh", "rhine_main", [(8.6821, 50.1109), (8.9169, 50.1328), (9.1521, 49.9770), (9.9534, 49.7913)]),
        ("kml", "vibepacking", "bavaria", [(11.5755, 48.1372), (11.3404, 47.9972), (11.0955, 47.4917), (11.3928, 47.2692)]),
        ("csv", "trekking", "berlin_brandenburg", [(13.4050, 52.5200), (13.0645, 52.3906), (12.5631, 52.4125), (12.3731, 51.3397), (11.9690, 51.4828)]),
        ("gpx", "fastbike", "swiss_alps", [(8.5417, 47.3769), (8.7241, 47.4988), (9.3767, 47.4245), (9.7471, 47.5031)]),
        ("kml", "gravel", "north_germany", [(9.9937, 53.5511), (10.4115, 53.2464), (10.0805, 52.6241), (9.7320, 52.3759)]),
        ("csv", "mtb", "harz_central", [(10.4290, 51.9060), (10.5620, 51.8806), (10.7853, 51.8350), (10.6105, 51.7259)]),
    ]
    for fmt, prof, reg, pts in ms_fmt_specs:
        b.add(
            "multi_step",
            f"multistep_{fmt}_{reg}_{prof.replace('-', '_')}",
            reg,
            "mixed",
            prof,
            pts,
            params={"format": fmt},
            extra_tags=["multi_step_format"],
        )

    # Genuine four-tile long corridors (waypoints visit all 4 required tiles)
    four_tile_long = [
        ("ffm_schweinfurt_wue_nue", "tretvieh", ["frankfurt", "schweinfurt", "wuerzburg", "nuremberg"]),
        ("ffm_wue_nue_coburg", "vibepacking", ["frankfurt", "wuerzburg", "nuremberg", "coburg"]),
        ("ffm_wue_nue_halle", "car-vario", ["frankfurt", "wuerzburg", "nuremberg", "halle"]),
    ]
    for slug, prof, slugs in four_tile_long:
        places = [PLACE_BY_SLUG[s] for s in slugs]
        pts = [(p.lon, p.lat) for p in places]
        b.add(
            "long",
            f"four_tile_{slug}_{prof.replace('-', '_')}",
            "cross_tile",
            "mixed",
            prof,
            pts,
            extra_tags=["four_tile_corridor"],
        )

    # =========================================================================
    # 8. ALTERNATIVE ROUTES (alternativeidx = 1, 2, 3)
    # =========================================================================
    alt_corridors = [
        ("frankfurt_west", "rhine_main", "trekking", [(8.6821, 50.1109), (8.5600, 50.1100)]),
        ("munich_north", "bavaria", "fastbike", [(11.5755, 48.1372), (11.5518, 48.1755)]),
        ("berlin_cross", "berlin_brandenburg", "trekking", [(13.4540, 52.5155), (13.3040, 52.5165)]),
        ("hamburg_altona", "north_germany", "gravel", [(10.0440, 53.5860), (9.9350, 53.5520)]),
        ("cologne_ring", "rhine_ruhr", "fastbike", [(6.9570, 50.9375), (6.9130, 50.9280)]),
        ("zurich_lake", "swiss_alps", "trekking", [(8.5417, 47.3769), (8.4880, 47.3910)]),
        ("stuttgart_valley", "swabia_franconia", "car-vario", [(9.1829, 48.7758), (9.2170, 48.8050)]),
        ("freiburg_hill", "black_forest", "mtb", [(7.8529, 47.9955), (7.8930, 47.9860)]),
        ("heidelberg_river", "swabia_franconia", "hiking-mountain", [(8.7060, 49.4122), (8.6880, 49.4310)]),
        ("leipzig_park", "saxony_bohemia", "skating", [(12.3747, 51.3403), (12.3320, 51.3310)]),
        ("dresden_elbe", "saxony_bohemia", "trekking", [(13.7380, 51.0510), (13.8060, 51.0530)]),
        ("prague_vltava", "saxony_bohemia", "fastbike", [(14.4214, 50.0875), (14.4420, 50.1040)]),
        ("milan_city", "northern_italy", "moped", [(9.1900, 45.4642), (9.2370, 45.4840)]),
        ("utrecht_canal", "benelux", "vm-forum-liegerad-schnell", [(5.1214, 52.0907), (5.0660, 52.0950)]),
        ("frankfurt_wiesbaden", "rhine_main", "fastbike", [(8.6821, 50.1109), (8.2398, 50.0782)]),
        ("nuremberg_erlangen", "swabia_franconia", "trekking", [(11.0767, 49.4521), (11.0078, 49.5897)]),
        ("basel_loerrach", "alsace", "trekking", [(7.5886, 47.5596), (7.6615, 47.6156)]),
        ("salzburg_hellbrunn", "austrian_alps", "gravel", [(13.0450, 47.8008), (13.0610, 47.7620)]),
        # Cover the remaining standard profiles missing from the original set
        ("ffm_wiesbaden_vlt", "rhine_main", "fastbike-verylowtraffic", [(8.6821, 50.1109), (8.2398, 50.0782)]),
        ("cologne_bonn_nocost", "rhine_ruhr", "car-vario-nocost", [(6.9570, 50.9375), (7.0982, 50.7374)]),
        ("heidelberg_mannheim_shortest", "swabia_franconia", "shortest", [(8.6724, 49.3988), (8.4660, 49.4875)]),
        ("berlin_potsdam_velomobil", "berlin_brandenburg", "vm-forum-velomobil-schnell", [(13.4050, 52.5200), (13.0645, 52.3906)]),
        ("frankfurt_hanau_tretvieh", "rhine_main", "tretvieh", [(8.6821, 50.1109), (8.9169, 50.1328)]),
        ("freiburg_titisee_vibepacking", "black_forest", "vibepacking", [(7.8421, 47.9990), (8.1558, 47.9022)]),
    ]
    for slug, reg, prof, pts in alt_corridors:
        for alt_idx in (1, 2, 3):
            b.add(
                "alternatives",
                f"{slug}_alt{alt_idx}",
                reg,
                "urban",
                prof,
                pts,
                params={"alternativeidx": str(alt_idx)},
                extra_tags=[f"alt:{alt_idx}"],
            )

    # Multi-step alternatives (3-4 waypoints)
    alt_multistep_specs = [
        ("alt_ms_rhine", "rhine_main", "tretvieh", [(8.6821, 50.1109), (8.9169, 50.1328), (9.1521, 49.9770), (9.9534, 49.7913)]),
        ("alt_ms_alps", "bavaria", "vibepacking", [(11.5755, 48.1372), (11.3404, 47.9972), (11.0955, 47.4917), (11.3928, 47.2692)]),
        ("alt_ms_north", "north_germany", "fastbike", [(9.9937, 53.5511), (10.4115, 53.2464), (10.0805, 52.6241), (9.7320, 52.3759)]),
    ]
    for slug, reg, prof, pts in alt_multistep_specs:
        for alt_idx in (1, 2):
            b.add(
                "alternatives",
                f"{slug}_alt{alt_idx}",
                reg,
                "mixed",
                prof,
                pts,
                params={"alternativeidx": str(alt_idx)},
                extra_tags=["multi_step_alt", f"alt:{alt_idx}"],
            )

    # Non-GeoJSON alternatives
    alt_fmt_specs = [
        ("gpx", "rhine_main", "tretvieh", [(8.6821, 50.1109), (8.5600, 50.1100)]),
        ("kml", "bavaria", "vibepacking", [(11.5755, 48.1372), (11.5518, 48.1755)]),
        ("csv", "berlin_brandenburg", "car-vario-nocost", [(13.4540, 52.5155), (13.3040, 52.5165)]),
        ("gpx", "swiss_alps", "shortest", [(8.5417, 47.3769), (8.4880, 47.3910)]),
        ("kml", "northern_italy", "gravel", [(9.1900, 45.4642), (9.2370, 45.4840)]),
        ("csv", "north_germany", "vm-forum-velomobil-schnell", [(9.9924, 53.5503), (10.0440, 53.5860)]),
    ]
    for fmt, reg, prof, pts in alt_fmt_specs:
        for alt_idx in (1, 2):
            b.add(
                "alternatives",
                f"alt_{fmt}_{reg}_{prof.replace('-', '_')}_a{alt_idx}",
                reg,
                "urban",
                prof,
                pts,
                params={"alternativeidx": str(alt_idx), "format": fmt},
                extra_tags=["non_geojson_alt", f"alt:{alt_idx}"],
            )

    # Long-distance alternatives
    alt_long_specs = [
        ("alt_long_ffm_wue", "rhine_main", "tretvieh", [(8.6821, 50.1109), (9.9534, 49.7913)]),
        ("alt_long_muc_salz", "bavaria", "vibepacking", [(11.5755, 48.1372), (13.0550, 47.8095)]),
        ("alt_long_ber_lei", "berlin_brandenburg", "fastbike", [(13.4050, 52.5200), (12.3731, 51.3397)]),
        ("alt_long_cgn_ffm", "rhine_ruhr", "vm-forum-velomobil-schnell", [(6.9570, 50.9375), (8.6821, 50.1109)]),
    ]
    for slug, reg, prof, pts in alt_long_specs:
        for alt_idx in (1, 2):
            b.add(
                "alternatives",
                f"{slug}_a{alt_idx}",
                reg,
                "mixed",
                prof,
                pts,
                params={"alternativeidx": str(alt_idx)},
                extra_tags=["long_alt", f"alt:{alt_idx}"],
            )

    # =========================================================================
    # 9. NO-GO ZONES (hard/soft circles, polygons, polylines, combos) (~58)
    # =========================================================================
    nogo_bases = [
        ("frankfurt", "rhine_main", (8.6821, 50.1109), (8.6512, 50.1155)),
        ("munich", "bavaria", (11.5755, 48.1372), (11.5340, 48.1520)),
        ("berlin", "berlin_brandenburg", (13.4132, 52.5219), (13.3777, 52.5163)),
        ("hamburg", "north_germany", (9.9924, 53.5503), (9.9350, 53.5520)),
        ("cologne", "rhine_ruhr", (6.9570, 50.9375), (6.9170, 50.9510)),
        ("zurich", "swiss_alps", (8.5417, 47.3769), (8.5180, 47.3710)),
        ("stuttgart", "swabia_franconia", (9.1829, 48.7758), (9.1560, 48.7740)),
        ("leipzig", "saxony_bohemia", (12.3747, 51.3403), (12.3320, 51.3310)),
        ("dresden", "saxony_bohemia", (13.7380, 51.0510), (13.7900, 51.0440)),
        ("milan", "northern_italy", (9.1900, 45.4642), (9.1730, 45.4760)),
        ("basel", "alsace", (7.5880, 47.5582), (7.5760, 47.5680)),
        ("hannover", "north_germany", (9.7380, 52.3745), (9.7130, 52.3690)),
    ]
    for idx, (city, reg, p1, p2) in enumerate(nogo_bases):
        mx = round((p1[0] + p2[0]) * 0.5, 5)
        my = round((p1[1] + p2[1]) * 0.5, 5)
        prof = ["trekking", "fastbike", "car-vario", "gravel", "mtb", "hiking-mountain", "tretvieh", "vibepacking"][idx % 8]

        # Hard circle
        b.add(
            "nogos",
            f"circle_hard_{city}",
            reg,
            "urban",
            prof,
            [p1, p2],
            params={"nogos": f"{mx},{my},300"},
            extra_tags=["nogo_circle", "nogo_hard"],
        )
        # Soft weighted circle
        weight = [2, 5, 15, 50][idx % 4]
        b.add(
            "nogos",
            f"circle_soft_w{weight}_{city}",
            reg,
            "urban",
            prof,
            [p1, p2],
            params={"nogos": f"{mx},{my},450,{weight}"},
            extra_tags=["nogo_circle", "nogo_soft"],
        )
        # Polygon around midpoint
        dx, dy = 0.003, 0.002
        poly = f"{mx-dx:.5f},{my-dy:.5f},{mx+dx:.5f},{my-dy:.5f},{mx+dx:.5f},{my+dy:.5f},{mx-dx:.5f},{my+dy:.5f}"
        if idx % 3 == 0:
            poly += ",8"  # soft polygon
        b.add(
            "nogos",
            f"polygon_{city}",
            reg,
            "urban",
            prof,
            [p1, p2],
            params={"polygons": poly},
            extra_tags=["nogo_polygon"],
        )
        # Polyline barrier cutting across midpoint
        line = f"{mx:.5f},{my-0.004:.5f},{mx:.5f},{my+0.004:.5f}"
        if idx % 2 == 1:
            line += ",10"
        b.add(
            "nogos",
            f"polyline_{city}",
            reg,
            "urban",
            prof,
            [p1, p2],
            params={"polylines": line},
            extra_tags=["nogo_polyline"],
        )
        # Multi-nogo combo for half the cities
        if idx < 10:
            q1x = round(p1[0] + (p2[0] - p1[0]) * 0.35, 5)
            q1y = round(p1[1] + (p2[1] - p1[1]) * 0.35, 5)
            q2x = round(p1[0] + (p2[0] - p1[0]) * 0.65, 5)
            q2y = round(p1[1] + (p2[1] - p1[1]) * 0.65, 5)
            b.add(
                "nogos",
                f"combo_{city}",
                reg,
                "urban",
                prof,
                [p1, p2],
                params={
                    "nogos": f"{q1x},{q1y},220|{q2x},{q2y},220,6",
                    "polygons": f"{mx-0.0015:.5f},{my-0.0015:.5f},{mx+0.0015:.5f},{my-0.0015:.5f},{mx+0.0015:.5f},{my+0.0015:.5f},{mx-0.0015:.5f},{my+0.0015:.5f},12",
                },
                extra_tags=["nogo_combo"],
            )

    # 9b. DENSE / COMPLEX NOGO STRESS CASES
    stress_bases: list[tuple[str, str, str, tuple[float, float], tuple[float, float]]] = [
        ("frankfurt_hanau", "rhine_main", "tretvieh", (8.6821, 50.1109), (8.9169, 50.1328)),
        ("munich_starnberg", "bavaria", "vibepacking", (11.5755, 48.1372), (11.3404, 47.9972)),
        ("berlin_potsdam", "berlin_brandenburg", "trekking", (13.4050, 52.5200), (13.0645, 52.3906)),
        ("cologne_bonn", "rhine_ruhr", "gravel", (6.9570, 50.9375), (7.0982, 50.7374)),
        ("hamburg_lueneburg", "north_germany", "fastbike", (9.9937, 53.5511), (10.4115, 53.2464)),
        ("heidelberg_mannheim", "swabia_franconia", "car-vario", (8.6724, 49.3988), (8.4660, 49.4875)),
    ]

    # Large polygons: 32-, 64-, and 128-vertex polygons around corridor midpoints
    for s_idx, (bname, reg, prof, p1, p2) in enumerate(stress_bases):
        mx, my = interpolate_point(p1, p2, 0.5)
        for n_vertices, weight in ((32, None), (64, 5), (128, None)):
            rot = (s_idx * 37 + n_vertices) % 360
            poly = polygon_around(mx, my, 420, n_vertices, rot, weight)
            b.add(
                "nogos",
                f"stress_polygon_{n_vertices}v_{bname}",
                reg,
                "mixed",
                prof,
                [p1, p2],
                params={"polygons": poly},
                extra_tags=[
                    "nogo_stress",
                    "nogo_polygon",
                    f"nogo_polygon_{n_vertices}v",
                    "nogo_hard" if weight is None else "nogo_soft",
                ],
            )

    # Multiple overlapping polygons: 4 and 8 shapes around midpoint (| separated)
    for s_idx, (bname, reg, prof, p1, p2) in enumerate(stress_bases[:4]):
        mx, my = interpolate_point(p1, p2, 0.5)
        for n_polys, weight in ((4, None), (8, 10)):
            pieces = []
            for j in range(n_polys):
                ang = 2 * math.pi * j / n_polys
                cx, cy = offset_point(mx, my, 110 + (j % 3) * 35, math.degrees(ang))
                pieces.append(polygon_around(cx, cy, 240, 8, ang * 57.3 + s_idx * 11, weight))
            b.add(
                "nogos",
                f"stress_overlap_{n_polys}poly_{bname}",
                reg,
                "mixed",
                prof,
                [p1, p2],
                params={"polygons": "|".join(pieces)},
                extra_tags=[
                    "nogo_stress",
                    "nogo_polygon",
                    "nogo_overlap",
                    f"nogo_overlap_{n_polys}",
                    "nogo_hard" if weight is None else "nogo_soft",
                ],
            )

    # Dense circle barriers: 16, 32, and 64 circles along/near the corridor
    for s_idx, (bname, reg, prof, p1, p2) in enumerate(stress_bases[:4]):
        for n_circles, radius_m, weight in ((16, 120, None), (32, 90, 5), (64, 60, None)):
            circles = circle_chain(p1, p2, n_circles, radius_m, weight, jitter_m=(s_idx % 2) * 45)
            b.add(
                "nogos",
                f"stress_circles_{n_circles}_{bname}",
                reg,
                "mixed",
                prof,
                [p1, p2],
                params={"nogos": circles},
                extra_tags=[
                    "nogo_stress",
                    "nogo_circle",
                    f"nogo_circles_{n_circles}",
                    "nogo_hard" if weight is None else "nogo_soft",
                ],
            )

    # Combined polygon + polyline + circle combos across wide soft weights
    soft_weights = ["0.5", "2", "10", "50", "200", "500"]
    for w_idx, weight in enumerate(soft_weights):
        bname, reg, prof, p1, p2 = stress_bases[w_idx % len(stress_bases)]
        c_lon, c_lat = interpolate_point(p1, p2, 0.32)
        mx, my = interpolate_point(p1, p2, 0.5)
        l_lon, l_lat = interpolate_point(p1, p2, 0.68)
        bearing = math.degrees(
            math.atan2(
                (p2[0] - p1[0]) * math.cos(math.radians((p1[1] + p2[1]) * 0.5)),
                p2[1] - p1[1],
            )
        )
        l1 = offset_point(l_lon, l_lat, 420, bearing + 90)
        l2 = offset_point(l_lon, l_lat, 420, bearing - 90)
        b.add(
            "nogos",
            f"stress_combo_w{weight}_{bname}",
            reg,
            "mixed",
            prof,
            [p1, p2],
            params={
                "nogos": f"{c_lon:.5f},{c_lat:.5f},150,{weight}",
                "polygons": polygon_around(mx, my, 230, 10, 25, weight),
                "polylines": format_shape([l1, l2], weight),
            },
            extra_tags=[
                "nogo_stress",
                "nogo_combo",
                "nogo_combo_soft",
                f"nogo_weight:{weight}",
            ],
        )

    # Cross-feature nogo cases: multi-step + nogo
    nogo_ms_specs = [
        ("nogo_ms_rhine", "rhine_main", "tretvieh", [(8.6821, 50.1109), (8.9169, 50.1328), (9.1521, 49.9770), (9.9534, 49.7913)]),
        ("nogo_ms_alps", "bavaria", "vibepacking", [(11.5755, 48.1372), (11.3404, 47.9972), (11.0955, 47.4917), (11.3928, 47.2692)]),
        ("nogo_ms_north", "north_germany", "fastbike", [(9.9937, 53.5511), (10.4115, 53.2464), (10.0805, 52.6241), (9.7320, 52.3759)]),
        ("nogo_ms_swiss", "swiss_alps", "trekking", [(8.5417, 47.3769), (8.7241, 47.4988), (9.3767, 47.4245), (9.7471, 47.5031)]),
    ]
    for slug, reg, prof, pts in nogo_ms_specs:
        mid1 = interpolate_point(pts[0], pts[1], 0.5)
        mid2 = interpolate_point(pts[2], pts[3], 0.5)
        b.add(
            "nogos",
            slug,
            reg,
            "mixed",
            prof,
            pts,
            params={
                "nogos": f"{mid1[0]:.5f},{mid1[1]:.5f},260,10|{mid2[0]:.5f},{mid2[1]:.5f},200",
                "polygons": polygon_around(mid2[0], mid2[1], 180, 6, 45, 20),
            },
            extra_tags=["nogo_stress", "nogo_combo", "multi_step_nogo"],
        )

    # Cross-feature nogo cases: roundtrip + nogo
    nogo_rt_specs = [
        ("frankfurt_rt_nogo", "rhine_main", "tretvieh", (8.6821, 50.1109), 2500, 45, 4),
        ("munich_rt_nogo", "bavaria", "vibepacking", (11.5755, 48.1372), 3000, 120, 5),
        ("berlin_rt_nogo", "berlin_brandenburg", "trekking", (13.4050, 52.5200), 4000, 210, 4),
    ]
    for slug, reg, prof, pt, radius, direction, rpts in nogo_rt_specs:
        c_lon, c_lat = offset_point(pt[0], pt[1], 900, direction + 180)
        b.add(
            "nogos",
            slug,
            reg,
            "urban",
            prof,
            [pt],
            params={
                "engineMode": "4",
                "roundtripDistance": str(radius),
                "roundtripDirection": str(direction),
                "roundtripPoints": str(rpts),
                "allowSameway": "0",
                "nogos": f"{c_lon},{c_lat},180,10",
            },
            extra_tags=["nogo_stress", "roundtrip_nogo", "nogo_combo"],
            beeline_override=int(round(2 * math.pi * radius)),
        )

    # Cross-feature nogo cases: alternative + nogo
    nogo_alt_specs = [
        ("alt_nogo_rhine", "rhine_main", "tretvieh", [(8.6821, 50.1109), (8.9169, 50.1328)], 1),
        ("alt_nogo_alps", "bavaria", "vibepacking", [(11.5755, 48.1372), (11.3404, 47.9972)], 2),
        ("alt_nogo_north", "north_germany", "fastbike", [(9.9937, 53.5511), (10.4115, 53.2464)], 3),
    ]
    for slug, reg, prof, pts, alt_idx in nogo_alt_specs:
        mx, my = interpolate_point(pts[0], pts[1], 0.5)
        b.add(
            "nogos",
            slug,
            reg,
            "mixed",
            prof,
            pts,
            params={
                "alternativeidx": str(alt_idx),
                "nogos": f"{mx:.5f},{my:.5f},300,10",
            },
            extra_tags=["nogo_stress", "nogo_combo", "alternative_nogo", f"alt:{alt_idx}"],
        )

    # Cross-feature nogo cases: nogo + GPX / KML / CSV outputs
    nogo_fmt_specs = [
        ("gpx", "north_germany", "tretvieh", (9.9937, 53.5511), (10.4115, 53.2464)),
        ("kml", "swiss_alps", "vibepacking", (8.5417, 47.3769), (8.7241, 47.4988)),
        ("csv", "saxony_bohemia", "trekking", (11.0299, 50.9848), (11.3235, 50.9795)),
    ]
    for fmt, reg, prof, p1, p2 in nogo_fmt_specs:
        mx, my = interpolate_point(p1, p2, 0.5)
        b.add(
            "nogos",
            f"nogo_{fmt}_{prof.replace('-', '_')}",
            reg,
            "mixed",
            prof,
            [p1, p2],
            params={
                "format": fmt,
                "nogos": f"{mx:.5f},{my:.5f},220",
                "polygons": polygon_around(mx, my, 160, 6, 30, 10),
            },
            extra_tags=["nogo_stress", "nogo_format", "nogo_combo"],
        )

    # Cross-feature nogo cases: nogo on long routes
    nogo_long_specs = [
        ("long_nogo_ffm_wue", "rhine_main", "tretvieh", [(8.6821, 50.1109), (9.9534, 49.7913)]),
        ("long_nogo_muc_salz", "bavaria", "vibepacking", [(11.5755, 48.1372), (13.0550, 47.8095)]),
        ("long_nogo_ber_lei", "berlin_brandenburg", "fastbike", [(13.4050, 52.5200), (12.3731, 51.3397)]),
    ]
    for slug, reg, prof, pts in nogo_long_specs:
        mx, my = interpolate_point(pts[0], pts[1], 0.5)
        b.add(
            "nogos",
            slug,
            reg,
            "mixed",
            prof,
            pts,
            params={
                "nogos": f"{mx:.5f},{my:.5f},600,25",
                "polygons": polygon_around(mx, my, 450, 12, 0, 15),
            },
            extra_tags=["nogo_stress", "nogo_combo", "long_nogo"],
        )

    # =========================================================================
    # 10. PROFILE PARAMETER OVERRIDES
    # =========================================================================
    override_specs: list[tuple[str, str, str, list[tuple[float, float]], dict[str, str]]] = [
        ("trek_avoid_unsafe_ffm", "rhine_main", "trekking", [(8.6821, 50.1109), (8.5600, 50.1100)], {"profile:avoid_unsafe": "1"}),
        ("trek_stick_cycle_ffm", "rhine_main", "trekking", [(8.6821, 50.1109), (8.9169, 50.1328)], {"profile:stick_to_cycleroutes": "1"}),
        ("trek_ignore_cycle_ffm", "rhine_main", "trekking", [(8.6821, 50.1109), (8.9169, 50.1328)], {"profile:ignore_cycleroutes": "1"}),
        ("trek_no_steps_heidelberg", "swabia_franconia", "trekking", [(8.7060, 49.4122), (8.6880, 49.4310)], {"profile:allow_steps": "0"}),
        ("trek_no_ferries_rhine", "rhine_main", "trekking", [(8.2473, 49.9929), (8.2398, 50.0782)], {"profile:allow_ferries": "0"}),
        ("trek_combo_munich", "bavaria", "trekking", [(11.5755, 48.1372), (11.3404, 47.9972)], {"profile:avoid_unsafe": "1", "profile:stick_to_cycleroutes": "1", "profile:allow_steps": "0"}),
        ("trek_proposed_berlin", "berlin_brandenburg", "trekking", [(13.4050, 52.5200), (13.0645, 52.3906)], {"profile:use_proposed_cycleroutes": "1"}),
        ("trek_beeline_zurich", "swiss_alps", "trekking", [(8.5417, 47.3769), (8.7241, 47.4988)], {"profile:add_beeline": "1"}),
        ("car_avoid_motorways_ffm_wue", "swabia_franconia", "car-vario", [(8.6821, 50.1109), (9.9534, 49.7913)], {"profile:avoid_motorways": "1"}),
        ("car_avoid_toll_zurich_lugano", "swiss_alps", "car-vario", [(8.5417, 47.3769), (8.9511, 46.0037)], {"profile:avoid_toll": "1"}),
        ("car_avoid_unpaved_blackforest", "black_forest", "car-vario", [(7.8421, 47.9990), (8.1558, 47.9022)], {"profile:avoid_unpaved": "1"}),
        ("car_avoid_both_milan_verona", "northern_italy", "car-vario", [(9.1900, 45.4642), (10.9916, 45.4384)], {"profile:avoid_motorways": "1", "profile:avoid_toll": "1"}),
        ("car_avoid_all_munich_innsbruck", "austrian_alps", "car-vario", [(11.5755, 48.1372), (11.3928, 47.2692)], {"profile:avoid_motorways": "1", "profile:avoid_toll": "1", "profile:avoid_unpaved": "1"}),
        ("car_nocost_no_mw_cologne_bonn", "rhine_ruhr", "car-vario-nocost", [(6.9570, 50.9375), (7.0982, 50.7374)], {"profile:avoid_motorways": "1"}),
        ("car_nocost_no_toll_innsbruck_bz", "austrian_alps", "car-vario-nocost", [(11.3928, 47.2692), (11.3548, 46.4983)], {"profile:avoid_toll": "1"}),
        ("car_nocost_no_unpaved_harz", "harz_central", "car-vario-nocost", [(10.4290, 51.9060), (10.7853, 51.8350)], {"profile:avoid_unpaved": "1"}),
        ("hike_elev_freiburg", "black_forest", "hiking-mountain", [(7.8421, 47.9990), (7.9100, 47.9750)], {"profile:consider_elevation": "1"}),
        ("hike_forest_freiburg", "black_forest", "hiking-mountain", [(7.8421, 47.9990), (7.9100, 47.9750)], {"profile:consider_forest": "1"}),
        ("hike_river_heidelberg", "swabia_franconia", "hiking-mountain", [(8.7060, 49.4122), (8.7580, 49.4170)], {"profile:consider_river": "1"}),
        ("hike_iswet_harz", "harz_central", "hiking-mountain", [(10.4290, 51.9060), (10.5620, 51.8806)], {"profile:iswet": "1"}),
        ("hike_sac1_garmisch", "bavaria", "hiking-mountain", [(11.0955, 47.4917), (11.2621, 47.4418)], {"profile:SAC_scale_limit": "1"}),
        ("hike_sac4_interlaken", "swiss_alps", "hiking-mountain", [(7.8632, 46.6863), (8.0414, 46.6242)], {"profile:SAC_scale_limit": "4", "profile:SAC_scale_preferred": "2"}),
        ("hike_noise_town_salzburg", "austrian_alps", "hiking-mountain", [(13.0550, 47.8095), (13.0610, 47.7620)], {"profile:consider_noise": "1", "profile:consider_town": "1"}),
        ("hike_pref_innsbruck", "austrian_alps", "hiking-mountain", [(11.3928, 47.2692), (11.4110, 47.2320)], {"profile:hiking_routes_preference": "1.0"}),
        ("skate_cobble_berlin", "berlin_brandenburg", "skating", [(13.4132, 52.5219), (13.3040, 52.5165)], {"profile:penalize_cobblestone": "1"}),
        ("skate_traffic4_munich", "bavaria", "skating", [(11.5755, 48.1372), (11.6130, 48.1510)], {"profile:traffic_sensitivity": "4"}),
        ("skate_no_steps_hamburg", "north_germany", "skating", [(9.9924, 53.5503), (9.9540, 53.5760)], {"profile:allow_steps": "0", "profile:prefer_smooth_asphalt": "1"}),
        ("skate_river_forest_cologne", "rhine_ruhr", "skating", [(6.9570, 50.9375), (6.9930, 50.8920)], {"profile:consider_river": "1", "profile:consider_forest": "1"}),
        ("velo_avoid_elev_stuttgart", "swabia_franconia", "vm-forum-velomobil-schnell", [(9.1829, 48.7758), (9.0576, 48.5216)], {"profile:avoid_elevation": "10"}),
        ("velo_avoid_main_frankfurt", "rhine_main", "vm-forum-velomobil-schnell", [(8.6821, 50.1109), (8.9169, 50.1328)], {"profile:avoid_main_roads": "9", "profile:no_wrong_oneway": "1"}),
        ("velo_avoid_cw_munich", "bavaria", "vm-forum-velomobil-schnell", [(11.5755, 48.1372), (11.3404, 47.9972)], {"profile:avoid_cycleways": "10", "profile:avoid_bad_ways": "10"}),
        ("liege_no_steps_zurich", "swiss_alps", "vm-forum-liegerad-schnell", [(8.5417, 47.3769), (8.7241, 47.4988)], {"profile:no_steps": "1", "profile:avoid_elevation": "8"}),
        ("liege_small_roads_utrecht", "benelux", "vm-forum-liegerad-schnell", [(5.1214, 52.0907), (5.8987, 51.9851)], {"profile:avoid_small_roads": "8", "profile:avoid_main_roads": "2"}),
        ("mtb_correct_via_freiburg", "black_forest", "mtb", [(7.8421, 47.9990), (7.8750, 47.9950), (7.8930, 47.9860)], {"profile:correctMisplacedViaPoints": "1", "profile:correctMisplacedViaPointsDistance": "600"}),
        ("mtb_proposed_harz", "harz_central", "mtb", [(10.4290, 51.9060), (10.6105, 51.7259)], {"profile:use_proposed_cycleroutes": "1"}),
        ("fastbike_no_steps_prague", "saxony_bohemia", "fastbike", [(14.4214, 50.0875), (14.3940, 50.1000)], {"profile:allow_steps": "0"}),
        ("fastbike_no_ferries_hamburg", "north_germany", "fastbike", [(9.9924, 53.5503), (9.9830, 53.4610)], {"profile:allow_ferries": "0"}),
        ("fastbike_vlt_no_ferries_basel", "alsace", "fastbike-verylowtraffic", [(7.5880, 47.5582), (7.6480, 47.5850)], {"profile:allow_ferries": "0"}),
        ("gravel_roundabouts_off_dresden", "saxony_bohemia", "gravel", [(13.7380, 51.0510), (13.9410, 50.9624)], {"profile:turnInstructionRoundabouts": "0"}),
        ("gravel_beeline_leipzig", "saxony_bohemia", "gravel", [(12.3731, 51.3397), (11.9690, 51.4828)], {"profile:add_beeline": "1"}),
        ("moped_beeline_milan", "northern_italy", "moped", [(9.1900, 45.4642), (9.0852, 45.8081)], {"profile:add_beeline": "1"}),
        ("shortest_proposed_cologne", "rhine_ruhr", "shortest", [(6.9570, 50.9375), (6.7735, 51.2277)], {"profile:use_proposed_cycleroutes": "1"}),
        ("trek_mass_power_alps", "swiss_alps", "trekking", [(7.8632, 46.6863), (8.0414, 46.6242)], {"profile:totalMass": "115", "profile:bikerPower": "150"}),
        ("fastbike_power_bolzano", "northern_italy", "fastbike", [(11.3548, 46.4983), (11.6560, 46.7150)], {"profile:totalMass": "80", "profile:bikerPower": "250"}),
        ("car_override_berlin_leipzig", "saxony_bohemia", "car-vario", [(13.4050, 52.5200), (12.3731, 51.3397)], {"profile:avoid_motorways": "1"}),
        ("car_override_stuttgart_ulm", "swabia_franconia", "car-vario", [(9.1829, 48.7758), (9.9876, 48.4011)], {"profile:avoid_motorways": "1", "profile:avoid_unpaved": "1"}),
        ("trek_override_hannover_celle", "north_germany", "trekking", [(9.7320, 52.3759), (10.0805, 52.6241)], {"profile:stick_to_cycleroutes": "1"}),
        ("trek_override_strasbourg_colmar", "alsace", "trekking", [(7.7521, 48.5734), (7.3585, 48.0794)], {"profile:avoid_unsafe": "1"}),
        # tretvieh custom long-distance profile overrides
        ("tretvieh_gravel_bike_blackforest", "black_forest", "tretvieh", [(7.8421, 47.9990), (8.1558, 47.9022)], {"profile:gravel_bike": "1"}),
        ("tretvieh_wet_munich_starnberg", "bavaria", "tretvieh", [(11.5755, 48.1372), (11.3404, 47.9972)], {"profile:assume_wet_conditions": "1"}),
        ("tretvieh_direct_uphill_alps", "austrian_alps", "tretvieh", [(11.0955, 47.4917), (11.3928, 47.2692)], {"profile:uphillcost": "52", "profile:uphillcutoff": "0.8"}),
        ("tretvieh_multiday_uphill_ffm_wue", "rhine_main", "tretvieh", [(8.6821, 50.1109), (9.9534, 49.7913)], {"profile:uphillcost": "30", "profile:uphillcutoff": "1.1"}),
        ("tretvieh_dayride_uphill_stuttgart_ulm", "swabia_franconia", "tretvieh", [(9.1829, 48.7758), (9.9876, 48.4011)], {"profile:uphillcost": "18", "profile:uphillcutoff": "1.3"}),
        ("tretvieh_traffic3_ffm_hanau", "rhine_main", "tretvieh", [(8.6821, 50.1109), (8.9169, 50.1328)], {"profile:consider_traffic": "3"}),
        ("tretvieh_traffic0_berlin_potsdam", "berlin_brandenburg", "tretvieh", [(13.4050, 52.5200), (13.0645, 52.3906)], {"profile:consider_traffic": "0"}),
        ("tretvieh_allow_motorways_munich_innsbruck", "bavaria", "tretvieh", [(11.5755, 48.1372), (11.3928, 47.2692)], {"profile:allow_motorways": "1"}),
        ("tretvieh_mass_power_alps", "swiss_alps", "tretvieh", [(7.8632, 46.6863), (8.0414, 46.6242)], {"profile:totalMass": "115", "profile:bikerPower": "165"}),
        ("tretvieh_combo_harz", "harz_central", "tretvieh", [(10.4290, 51.9060), (10.7853, 51.8350)], {"profile:gravel_bike": "1", "profile:assume_wet_conditions": "1", "profile:consider_traffic": "3"}),
        # vibepacking gravel/bikepacking overrides
        ("vibepacking_intensity0_freiburg_titisee", "black_forest", "vibepacking", [(7.8421, 47.9990), (8.1558, 47.9022)], {"profile:gravel_intensity": "0"}),
        ("vibepacking_intensity1_munich_starnberg", "bavaria", "vibepacking", [(11.5755, 48.1372), (11.3404, 47.9972)], {"profile:gravel_intensity": "1"}),
        ("vibepacking_intensity2_harz", "harz_central", "vibepacking", [(10.4290, 51.9060), (10.7853, 51.8350)], {"profile:gravel_intensity": "2"}),
        ("vibepacking_loaded_alps", "austrian_alps", "vibepacking", [(11.0955, 47.4917), (11.3928, 47.2692)], {"profile:bikepacking_loaded": "1"}),
        ("vibepacking_wet_blackforest", "black_forest", "vibepacking", [(7.8421, 47.9990), (8.1558, 47.9022)], {"profile:assume_wet_conditions": "1"}),
        ("vibepacking_rivers_rhine", "rhine_main", "vibepacking", [(8.2398, 50.0782), (8.2473, 49.9929)], {"profile:prefer_rivers": "1"}),
        ("vibepacking_avoid_towns_ffm", "rhine_main", "vibepacking", [(8.6821, 50.1109), (8.9169, 50.1328)], {"profile:avoid_towns": "1"}),
        ("vibepacking_uphill_swiss", "swiss_alps", "vibepacking", [(8.5417, 47.3769), (8.7241, 47.4988)], {"profile:base_uphillcost": "40", "profile:base_uphillcutoff": "1.0"}),
        ("vibepacking_combo_loaded_wet", "saxony_bohemia", "vibepacking", [(13.7373, 51.0504), (13.9410, 50.9624)], {"profile:gravel_intensity": "2", "profile:bikepacking_loaded": "1", "profile:assume_wet_conditions": "1", "profile:avoid_towns": "1"}),
        ("vibepacking_combo_river_uphill", "rhine_ruhr", "vibepacking", [(7.5890, 50.3569), (6.9570, 50.9375)], {"profile:prefer_rivers": "1", "profile:base_uphillcost": "60", "profile:base_uphillcutoff": "0.8"}),
    ]
    for slug, reg, prof, pts, ov in override_specs:
        b.add("profile_overrides", slug, reg, "mixed", prof, pts, params=ov, extra_tags=["profile_override"])

    # =========================================================================
    # 11. FORMATS, TURN INSTRUCTIONS (0..9), HEADINGS, POIs, METADATA (~64)
    # =========================================================================
    fmt_corridors = [
        ("ffm_city", "rhine_main", "trekking", [(8.6821, 50.1109), (8.6512, 50.1155)]),
        ("muc_city", "bavaria", "fastbike", [(11.5755, 48.1372), (11.5340, 48.1520)]),
        ("ber_city", "berlin_brandenburg", "gravel", [(13.4132, 52.5219), (13.3777, 52.5163)]),
        ("ham_city", "north_germany", "car-vario", [(9.9924, 53.5503), (9.9350, 53.5520)]),
        ("cgn_city", "rhine_ruhr", "mtb", [(6.9570, 50.9375), (6.9170, 50.9510)]),
        ("zrh_city", "swiss_alps", "hiking-mountain", [(8.5417, 47.3769), (8.5180, 47.3710)]),
        ("str_city", "alsace", "skating", [(7.7507, 48.5818), (7.7770, 48.5910)]),
        ("mil_city", "northern_italy", "moped", [(9.1900, 45.4642), (9.2040, 45.4859)]),
        ("ffm_hanau", "rhine_main", "trekking", [(8.6821, 50.1109), (8.9169, 50.1328)]),
        ("dre_mei", "saxony_bohemia", "fastbike", [(13.7373, 51.0504), (13.4712, 51.1636)]),
        ("inn_hall", "austrian_alps", "trekking", [(11.3933, 47.2686), (11.5060, 47.2810)]),
        ("ffm_via3", "rhine_main", "trekking", [(8.6821, 50.1109), (8.6650, 50.1200), (8.6512, 50.1155)]),
        ("ffm_vlt", "rhine_main", "fastbike-verylowtraffic", [(8.6821, 50.1109), (8.7712, 50.1330)]),
        ("cgn_nocost", "rhine_ruhr", "car-vario-nocost", [(6.9570, 50.9375), (7.0040, 50.9620)]),
        ("hd_shortest", "swabia_franconia", "shortest", [(8.7060, 49.4122), (8.6930, 49.4180)]),
        ("utrecht_liegerad", "benelux", "vm-forum-liegerad-schnell", [(5.1214, 52.0907), (5.0980, 52.0930)]),
        ("berlin_velomobil", "berlin_brandenburg", "vm-forum-velomobil-schnell", [(13.4132, 52.5219), (13.3777, 52.5163)]),
        ("ffm_tretvieh", "rhine_main", "tretvieh", [(8.6821, 50.1109), (8.9169, 50.1328)]),
        ("ffm_vibepacking", "rhine_main", "vibepacking", [(8.6821, 50.1109), (8.9169, 50.1328)]),
    ]
    # GPX, KML, CSV across all format corridors
    for idx, (slug, reg, prof, pts) in enumerate(fmt_corridors):
        for fmt in ("gpx", "kml", "csv"):
            extra: dict[str, str] = {"format": fmt}
            if fmt == "gpx" and idx % 2 == 0:
                extra["exportWaypoints"] = "1"
                extra["timode"] = "3"
            if fmt == "gpx" and idx % 3 == 0:
                extra["trackname"] = f"Suite_{slug}_Track"
            b.add("formats_and_hints", f"{fmt}_{slug}", reg, "urban", prof, pts, params=extra, extra_tags=[f"serializer:{fmt}"])

    # Every turn instruction mode timode=0..9 (10 routes)
    for ti in range(10):
        slug, reg, prof, pts = fmt_corridors[ti % len(fmt_corridors)]
        b.add(
            "formats_and_hints",
            f"timode_{ti}_{slug}",
            reg,
            "urban",
            prof,
            pts,
            params={"timode": str(ti), "format": "geojson"},
            extra_tags=[f"timode:{ti}"],
            expect_voice_hints=(ti >= 1),
        )

    # Initial heading constraints (8 routes)
    for idx, hdg in enumerate([0, 45, 90, 135, 180, 225, 270, 315]):
        slug, reg, prof, pts = fmt_corridors[idx]
        b.add(
            "formats_and_hints",
            f"heading_{hdg}_{slug}",
            reg,
            "urban",
            prof,
            pts,
            params={"heading": str(hdg), "format": "geojson"},
            extra_tags=["heading"],
        )

    # POIs & exportWaypoints & Unicode escaping (10 routes)
    poi_names = [
        "Cafe_Central",
        "O'Brien's Café Stop",
        "Bäckerei Müller & Söhne",
        "Aussichtspunkt_Nord",
        "Water Fountain 1",
    ]
    for idx in range(10):
        slug, reg, prof, pts = fmt_corridors[idx]
        mx = round((pts[0][0] + pts[-1][0]) * 0.5, 5)
        my = round((pts[0][1] + pts[-1][1]) * 0.5, 5)
        pname = poi_names[idx % len(poi_names)]
        fmt = "geojson" if idx % 2 == 0 else "gpx"
        b.add(
            "formats_and_hints",
            f"pois_{fmt}_{slug}_{idx}",
            reg,
            "urban",
            prof,
            pts,
            params={
                "format": fmt,
                "pois": f"{mx},{my},{pname}|{pts[0][0]:.5f},{pts[0][1]:.5f},Start Point",
                "exportWaypoints": "1",
                "exportCorrectedWaypoints": "1",
                "timode": "2",
            },
            extra_tags=["pois", "export_waypoints"],
        )

    # Explicit hint/turn cases for the newer custom profiles
    for idx, (slug, reg, prof, pts) in enumerate(fmt_corridors[17:19]):
        b.add(
            "formats_and_hints",
            f"timode_3_{slug}",
            reg,
            "urban",
            prof,
            pts,
            params={"timode": "3", "format": "geojson"},
            extra_tags=[f"timode:3"],
            expect_voice_hints=True,
        )
        b.add(
            "formats_and_hints",
            f"heading_90_{slug}",
            reg,
            "urban",
            prof,
            pts,
            params={"heading": "90", "format": "geojson"},
            extra_tags=["heading"],
        )

    # =========================================================================
    # 12. ROUNDTRIP MODE (engineMode=4)
    # =========================================================================
    rt_starts = [
        ("frankfurt", "rhine_main", "urban", (8.6821, 50.1109)),
        ("munich", "bavaria", "urban", (11.5755, 48.1372)),
        ("berlin", "berlin_brandenburg", "flat", (13.4050, 52.5200)),
        ("hamburg", "north_germany", "flat", (9.9937, 53.5511)),
        ("cologne", "rhine_ruhr", "flat", (6.9570, 50.9375)),
        ("zurich", "swiss_alps", "hilly", (8.5417, 47.3769)),
        ("freiburg", "black_forest", "mountain", (7.8421, 47.9990)),
        ("stuttgart", "swabia_franconia", "hilly", (9.1829, 48.7758)),
        ("nuremberg", "swabia_franconia", "flat", (11.0767, 49.4521)),
        ("leipzig", "saxony_bohemia", "flat", (12.3731, 51.3397)),
        ("dresden", "saxony_bohemia", "hilly", (13.7373, 51.0504)),
        ("hannover", "north_germany", "flat", (9.7320, 52.3759)),
        ("utrecht", "benelux", "flat", (5.1214, 52.0907)),
        ("basel", "alsace", "hilly", (7.5886, 47.5596)),
        ("strasbourg", "alsace", "flat", (7.7521, 48.5734)),
        ("heidelberg", "swabia_franconia", "hilly", (8.6724, 49.3988)),
        ("augsburg", "bavaria", "flat", (10.8978, 48.3705)),
        ("erfurt", "saxony_bohemia", "hilly", (11.0299, 50.9848)),
        ("wuerzburg", "swabia_franconia", "hilly", (9.9534, 49.7913)),
        ("salzburg", "austrian_alps", "mountain", (13.0550, 47.8095)),
        ("verona", "northern_italy", "flat", (10.9916, 45.4384)),
        ("prague", "saxony_bohemia", "hilly", (14.4378, 50.0755)),
    ]
    rt_configs = [
        ("trekking", 2000, 45, 4, "0"),
        ("fastbike", 5000, 120, 5, "0"),
        ("fastbike-verylowtraffic", 5500, 135, 4, "0"),
        ("gravel", 4000, 210, 4, "0"),
        ("mtb", 3000, 300, 5, "0"),
        ("hiking-mountain", 1500, 90, 3, "0"),
        ("car-vario", 8000, 0, 5, "0"),
        ("car-vario-nocost", 7500, 30, 4, "0"),
        ("moped", 4500, 60, 4, "0"),
        ("shortest", 1800, 270, 4, "0"),
        ("skating", 2500, 180, 4, "0"),
        ("vm-forum-liegerad-schnell", 6000, 225, 4, "0"),
        ("vm-forum-velomobil-schnell", 7000, 315, 5, "0"),
        ("tretvieh", 6000, 120, 5, "0"),
        ("vibepacking", 4500, 240, 5, "0"),
    ]
    for idx, (city, reg, terrain, pt) in enumerate(rt_starts):
        for variant in (0, 1):
            prof, radius, direction, rpts, _ = rt_configs[(idx * 2 + variant) % len(rt_configs)]
            sameway = "1" if ((idx * 2 + variant) % 9 == 0) else "0"
            params = {
                "engineMode": "4",
                "roundtripDistance": str(radius),
                "roundtripDirection": str(direction),
                "roundtripPoints": str(rpts),
                "allowSameway": sameway,
                "format": "geojson",
            }
            est_dist = radius * 2 if sameway == "1" else int(round(2 * math.pi * radius))
            b.add(
                "roundtrip",
                f"rt_{city}_{prof.replace('-', '_')}_r{radius}_d{direction}",
                reg,
                terrain,
                prof,
                [pt],
                params=params,
                extra_tags=["roundtrip", f"sameway:{sameway}"],
                beeline_override=est_dist,
            )

    # Roundtrip + nogo
    rt_nogo_extra = [
        ("frankfurt", "rhine_main", "urban", "tretvieh", (8.6821, 50.1109), 3000, 45, 4),
        ("munich", "bavaria", "urban", "vibepacking", (11.5755, 48.1372), 3500, 120, 5),
        ("gravel_zurich", "swiss_alps", "hilly", "gravel", (8.5417, 47.3769), 2800, 210, 4),
        ("trekking_leipzig", "saxony_bohemia", "flat", "trekking", (12.3731, 51.3397), 2400, 300, 4),
    ]
    for slug, reg, terrain, prof, pt, radius, direction, rpts in rt_nogo_extra:
        c_lon, c_lat = offset_point(pt[0], pt[1], 1000, direction + 180)
        b.add(
            "roundtrip",
            f"rt_nogo_{slug}_{prof.replace('-', '_')}",
            reg,
            terrain,
            prof,
            [pt],
            params={
                "engineMode": "4",
                "roundtripDistance": str(radius),
                "roundtripDirection": str(direction),
                "roundtripPoints": str(rpts),
                "allowSameway": "0",
                "nogos": f"{c_lon},{c_lat},180,10",
                "format": "geojson",
            },
            extra_tags=["roundtrip", "roundtrip_nogo", "nogo_combo"],
            beeline_override=int(round(2 * math.pi * radius)),
        )

    # Roundtrip + GPX / KML / CSV
    rt_fmt_extra = [
        ("gpx", "frankfurt", "rhine_main", "urban", "tretvieh", (8.6821, 50.1109), 3000, 60, 4),
        ("kml", "munich", "bavaria", "urban", "vibepacking", (11.5755, 48.1372), 3500, 150, 5),
        ("csv", "hamburg", "north_germany", "flat", "fastbike", (9.9937, 53.5511), 5000, 240, 4),
    ]
    for fmt, slug, reg, terrain, prof, pt, radius, direction, rpts in rt_fmt_extra:
        b.add(
            "roundtrip",
            f"rt_{fmt}_{slug}_{prof.replace('-', '_')}",
            reg,
            terrain,
            prof,
            [pt],
            params={
                "engineMode": "4",
                "roundtripDistance": str(radius),
                "roundtripDirection": str(direction),
                "roundtripPoints": str(rpts),
                "allowSameway": "0",
                "format": fmt,
            },
            extra_tags=["roundtrip", "roundtrip_format"],
            beeline_override=int(round(2 * math.pi * radius)),
        )

    # Roundtrip + profile overrides
    rt_override_extra = [
        ("frankfurt", "rhine_main", "tretvieh", (8.6821, 50.1109), 3200, 75, 5, {"profile:gravel_bike": "1", "profile:consider_traffic": "3"}),
        ("freiburg", "black_forest", "vibepacking", (7.8421, 47.9990), 2600, 200, 4, {"profile:gravel_intensity": "2", "profile:bikepacking_loaded": "1"}),
        ("cologne", "rhine_ruhr", "gravel", (6.9570, 50.9375), 3500, 120, 4, {"profile:assume_wet_conditions": "1"}),
        ("stuttgart", "swabia_franconia", "trekking", (9.1829, 48.7758), 2400, 240, 4, {"profile:avoid_unsafe": "1"}),
        ("innsbruck", "austrian_alps", "mtb", (11.3928, 47.2692), 1800, 300, 4, {"profile:use_proposed_cycleroutes": "1"}),
    ]
    for slug, reg, prof, pt, radius, direction, rpts, ov in rt_override_extra:
        params = {
            "engineMode": "4",
            "roundtripDistance": str(radius),
            "roundtripDirection": str(direction),
            "roundtripPoints": str(rpts),
            "allowSameway": "0",
            "format": "geojson",
        }
        params.update(ov)
        b.add(
            "roundtrip",
            f"rt_override_{slug}_{prof.replace('-', '_')}",
            reg,
            "mixed",
            prof,
            [pt],
            params=params,
            extra_tags=["roundtrip", "profile_override", "roundtrip_override"],
            beeline_override=int(round(2 * math.pi * radius)),
        )

    # =========================================================================
    # 13. POINT QUERIES: GetElev (engineMode=2) & GetInfo (engineMode=3)
    # =========================================================================
    pq_batches = [
        ("single_ffm", "rhine_main", "urban", [PLACE_BY_SLUG["frankfurt"]]),
        ("single_munich", "bavaria", "urban", [PLACE_BY_SLUG["munich"]]),
        ("single_innsbruck", "austrian_alps", "alpine", [PLACE_BY_SLUG["innsbruck"]]),
        ("single_zrh", "swiss_alps", "urban", [PLACE_BY_SLUG["zurich"]]),
        ("single_berlin", "berlin_brandenburg", "urban", [PLACE_BY_SLUG["berlin"]]),
        ("single_milan", "northern_italy", "urban", [PLACE_BY_SLUG["milan"]]),
        ("batch3_rhine_main", "rhine_main", "flat", [PLACE_BY_SLUG[s] for s in ("frankfurt", "mainz", "darmstadt")]),
        ("batch3_alps", "swiss_alps", "alpine", [PLACE_BY_SLUG[s] for s in ("interlaken", "grindelwald", "andermatt")]),
        ("batch3_harz", "harz_central", "mountain", [PLACE_BY_SLUG[s] for s in ("goslar", "wernigerode", "braunlage")]),
        ("batch5_north", "north_germany", "flat", [PLACE_BY_SLUG[s] for s in ("hamburg", "bremen", "hannover", "kiel", "luebeck")]),
        ("batch5_italy", "northern_italy", "mixed", [PLACE_BY_SLUG[s] for s in ("bolzano", "trento", "verona", "milan", "como")]),
        ("batch5_saxony", "saxony_bohemia", "hilly", [PLACE_BY_SLUG[s] for s in ("leipzig", "dresden", "erfurt", "weimar", "prague")]),
        ("batch8_cross_tile", "cross_tile", "mixed", [PLACE_BY_SLUG[s] for s in ("frankfurt", "wuerzburg", "nuremberg", "munich", "zurich", "basel", "hamburg", "berlin")]),
        ("batch10_alpine", "cross_tile", "alpine", [PLACE_BY_SLUG[s] for s in ("garmisch", "innsbruck", "bolzano", "merano", "chur", "davos", "st_moritz", "lugano", "salzburg", "villach")]),
        ("batch12_cities", "cross_tile", "urban", [PLACE_BY_SLUG[s] for s in ("cologne", "duesseldorf", "utrecht", "stuttgart", "freiburg", "strasbourg", "augsburg", "regensburg", "kassel", "magdeburg", "bern", "verona")]),
        ("batch15_europe", "cross_tile", "mixed", [PLACE_BY_SLUG[s] for s in ("frankfurt", "munich", "berlin", "hamburg", "cologne", "zurich", "stuttgart", "nuremberg", "leipzig", "dresden", "prague", "milan", "innsbruck", "salzburg", "basel")]),
    ]
    for idx, (slug, reg, terrain, places) in enumerate(pq_batches):
        pts = [(p.lon, p.lat) for p in places]
        prof = ["trekking", "fastbike", "car-vario", "hiking-mountain", "mtb", "gravel"][idx % 6]
        b.add(
            "point_query",
            f"get_elev_{slug}",
            reg,
            terrain,
            prof,
            pts,
            params={"engineMode": "2", "format": "geojson"},
            extra_tags=["get_elev", f"batch:{len(pts)}"],
            beeline_override=0,
        )
        b.add(
            "point_query",
            f"get_info_{slug}",
            reg,
            terrain,
            prof,
            pts,
            params={"engineMode": "3", "format": "geojson"},
            extra_tags=["get_info", f"batch:{len(pts)}"],
            beeline_override=0,
        )

    # Extra single-point urban GetElev/GetInfo queries with varied profiles
    extra_pq = [
        ("hannover", "skating"),
        ("duesseldorf", "moped"),
        ("utrecht", "vm-forum-velomobil-schnell"),
        ("bern", "shortest"),
        ("cologne", "tretvieh"),
        ("prague", "vibepacking"),
    ]
    for city, prof in extra_pq:
        reg, cpts = CITY_POINTS[city]
        pt = (cpts[0][1], cpts[0][2])
        b.add("point_query", f"get_elev_{city}", reg, "urban", prof, [pt], params={"engineMode": "2", "format": "geojson"}, extra_tags=["get_elev"], beeline_override=0)
        b.add("point_query", f"get_info_{city}", reg, "urban", prof, [pt], params={"engineMode": "3", "format": "geojson"}, extra_tags=["get_info"], beeline_override=0)

    suite: dict[str, Any] = {
        "schema_version": 1,
        "schema_revision": SCHEMA_REVISION,
        "name": "central-europe-1200",
        "description": (
            "Comprehensive functional test & performance benchmark corpus of 1,400+ distinct routes "
            "across Central Europe (E5_N45, E5_N50, E10_N45, E10_N50) covering all 15 standard activity "
            "profiles (including tretvieh and vibepacking; rail/river are auxiliary network profiles), "
            "micro-to-ultra distances, 2-to-32 waypoint multi-step tours, same-corridor multi-profile "
            "matrices, alternatives, circular/polygon/polyline no-gos including dense stress cases, "
            "profile parameter overrides, all output formats (GeoJSON/GPX/KML/CSV), turn instruction "
            "modes (0..9), roundtrips, batched GetElev/GetInfo queries, and deterministic stratified "
            "presets (smoke/quick/medium/full)."
        ),
        "required_tiles": list(REQUIRED_TILES),
        "tiles": {name: dict(bounds) for name, bounds in TILE_BOUNDS.items()},
        "profiles": list(ALL_PROFILES),
        "generator": {
            "script": "scripts/generate_route_suite.py",
            "revision": SCHEMA_REVISION,
            "seed": seed,
        },
        "routes": b.routes,
    }
    suite["presets"] = build_presets(suite["routes"], seed)
    suite["metadata"] = build_metadata(suite["routes"], suite["presets"])
    return suite


DISTANCE_TIERS = ("micro", "short", "medium", "long", "ultra")
ALL_FORMATS = ("geojson", "gpx", "kml", "csv")
ALL_ENGINE_MODES = ("routing", "roundtrip", "get_elev", "get_info")


def _route_sort_key(seed: int, preset: str, route: dict[str, Any]) -> tuple[int, str]:
    return (stable_hash_int(seed, preset, route["id"]), route["id"])


def _coverage_labels(route: dict[str, Any]) -> set[tuple[str, str]]:
    labels: set[tuple[str, str]] = {
        ("category", route["category"]),
        ("profile", route["profile"]),
        ("engine_mode", route["engine_mode"]),
        ("format", route["format"]),
    }
    for tile in route["tiles"]:
        labels.add(("tile", tile))
    for tag in route["tags"]:
        if tag in ("nogo_stress", "mix", "cross_tile", "multi_step", "roundtrip"):
            labels.add(("tag", tag))
    return labels


def _required_labels(include_features: bool) -> list[tuple[str, str]]:
    labels: list[tuple[str, str]] = []
    labels.extend(("category", c) for c in CATEGORIES)
    labels.extend(("profile", p) for p in ALL_PROFILES)
    labels.extend(("tile", t) for t in REQUIRED_TILES)
    labels.extend(("engine_mode", m) for m in ALL_ENGINE_MODES)
    labels.extend(("format", f) for f in ALL_FORMATS)
    if include_features:
        labels.append(("tag", "nogo_stress"))
    return labels


def _select_covering(
    routes: list[dict[str, Any]],
    required: list[tuple[str, str]],
    preset: str,
    seed: int,
    already: set[str] | None = None,
) -> list[str]:
    selected = set(already or set())
    label_map = {r["id"]: _coverage_labels(r) for r in routes}
    covered: set[tuple[str, str]] = set()
    for rid in selected:
        covered |= label_map[rid]
    uncovered = set(required) - covered
    picked: list[str] = []
    order_index = {r["id"]: i for i, r in enumerate(routes)}
    while uncovered:
        best_id: str | None = None
        best_key: tuple[int, int, int] | None = None
        for r in routes:
            rid = r["id"]
            if rid in selected:
                continue
            score = len(label_map[rid] & uncovered)
            if score == 0:
                continue
            key = (
                -score,
                stable_hash_int(seed, preset, rid),
                order_index[rid],
            )
            if best_key is None or key < best_key:
                best_key = key
                best_id = rid
        if best_id is None:
            break
        selected.add(best_id)
        picked.append(best_id)
        uncovered -= label_map[best_id]
    return picked


def _round_robin_fill(
    routes: list[dict[str, Any]],
    selected: set[str],
    target: int,
    preset: str,
    seed: int,
) -> None:
    by_cat: dict[str, list[dict[str, Any]]] = {c: [] for c in CATEGORIES}
    for r in routes:
        if r["id"] not in selected:
            by_cat.setdefault(r["category"], []).append(r)
    for cat in by_cat:
        by_cat[cat].sort(key=lambda r: _route_sort_key(seed, preset, r))
    cursors = {cat: 0 for cat in by_cat}
    cats = sorted(by_cat)
    idx = 0
    while len(selected) < target:
        progressed = False
        for _ in range(len(cats)):
            cat = cats[idx % len(cats)]
            idx += 1
            arr = by_cat[cat]
            cur = cursors[cat]
            while cur < len(arr) and arr[cur]["id"] in selected:
                cur += 1
            if cur < len(arr):
                selected.add(arr[cur]["id"])
                cursors[cat] = cur + 1
                progressed = True
                if len(selected) >= target:
                    break
        if not progressed:
            break


def _medium_stratum(route: dict[str, Any]) -> tuple[str, str, str]:
    if route["category"] in DISTANCE_TIERS:
        return (route["profile"], route["category"], "base")
    return (route["profile"], "feature", route["category"])


def _select_medium(routes: list[dict[str, Any]], seed: int, target: int = 300) -> set[str]:
    preset = "medium"
    selected: set[str] = set()
    selected.update(_select_covering(routes, _required_labels(include_features=True), preset, seed))

    groups: dict[tuple[str, str, str], list[dict[str, Any]]] = {}
    for r in routes:
        groups.setdefault(_medium_stratum(r), []).append(r)
    for key in list(groups):
        groups[key].sort(key=lambda r: _route_sort_key(seed, preset, r))

    quotas = {key: 1 for key in groups}
    remaining = max(0, target - len(groups))
    while remaining > 0:
        best_key = max(
            groups,
            key=lambda k: (
                len(groups[k]) / quotas[k],
                -stable_hash_int(seed, f"medium-stratum:{k}", k[0] + ":" + k[1] + ":" + k[2]),
            ),
        )
        quotas[best_key] += 1
        remaining -= 1

    for key, group in groups.items():
        for r in group[: quotas[key]]:
            selected.add(r["id"])

    selected.update(
        _select_covering(routes, _required_labels(include_features=True), preset, seed, selected)
    )
    return selected


def _preset_coverage(routes: list[dict[str, Any]], ids: set[str]) -> dict[str, list[str]]:
    chosen = [r for r in routes if r["id"] in ids]
    return {
        "categories": sorted({r["category"] for r in chosen}),
        "profiles": sorted({r["profile"] for r in chosen}),
        "tiles": sorted({t for r in chosen for t in r["tiles"]}),
        "formats": sorted({r["format"] for r in chosen}),
        "engine_modes": sorted({r["engine_mode"] for r in chosen}),
    }


def _is_fast_preset_candidate(route: dict[str, Any]) -> bool:
    """Exclude multi-decade-second outliers from fast smoke/quick presets.

    The heavy >280 km complex-profile ultras, 20-32 waypoint chains, and
    200+ km multi-alternative corridors remain fully covered by `medium` and `full`.
    """
    cat = route["category"]
    prof = route["profile"]
    beeline = route.get("beeline_m", 0)
    if cat == "ultra":
        if beeline > 280_000:
            return False
        if prof in ("vibepacking", "tretvieh", "vm-forum-velomobil-schnell"):
            return False
    if cat == "multi_step" and route.get("waypoints", 0) > 12:
        return False
    if cat == "alternatives" and beeline > 80_000:
        return False
    if cat == "long" and prof in ("vibepacking", "tretvieh") and beeline > 140_000:
        return False
    return True


def build_presets(routes: list[dict[str, Any]], seed: int) -> dict[str, Any]:
    smoke_target = 32
    quick_target = 84
    required_basic = _required_labels(include_features=True)
    fast_pool = [r for r in routes if _is_fast_preset_candidate(r)]

    smoke_selected: set[str] = set(_select_covering(fast_pool, required_basic, "smoke", seed))
    _round_robin_fill(fast_pool, smoke_selected, smoke_target, "smoke", seed)

    quick_selected: set[str] = set(_select_covering(fast_pool, required_basic, "quick", seed))
    _round_robin_fill(fast_pool, quick_selected, quick_target, "quick", seed)

    medium_selected = _select_medium(routes, seed, target=300)
    full_ids = {r["id"] for r in routes}
    preset_sets = {
        "smoke": smoke_selected,
        "quick": quick_selected,
        "medium": medium_selected,
        "full": full_ids,
    }

    descriptions = {
        "smoke": "Fast ~32-route sanity preset covering every category, profile, tile, engine mode, format, and nogo stress.",
        "quick": "Stratified ~84-route fast regression preset (alias: fast) across all categories, profiles, tiles, formats, and features.",
        "medium": "~300-route proportional stratified sample covering every profile x tier x feature stratum.",
        "full": "Complete generated corpus (all routes).",
    }

    presets: dict[str, Any] = {}
    for name in ("smoke", "quick", "medium", "full"):
        ids = preset_sets[name]
        ordered_ids = [r["id"] for r in routes if r["id"] in ids]
        presets[name] = {
            "description": descriptions[name],
            "aliases": ["fast"] if name == "quick" else [],
            "all": name == "full",
            "count": len(ordered_ids),
            "route_ids": ordered_ids,
            "coverage": _preset_coverage(routes, ids),
        }

    for r in routes:
        r["presets"] = [
            name for name in ("smoke", "quick", "medium", "full") if r["id"] in preset_sets[name]
        ]
    return presets


def build_metadata(routes: list[dict[str, Any]], presets: dict[str, Any]) -> dict[str, Any]:
    category_counts: dict[str, int] = {c: 0 for c in CATEGORIES}
    profile_counts: dict[str, int] = {p: 0 for p in ALL_PROFILES}
    tile_counts: dict[str, int] = {t: 0 for t in REQUIRED_TILES}
    format_counts: dict[str, int] = {f: 0 for f in ALL_FORMATS}
    feature_counts: dict[str, int] = {
        "alternative": 0,
        "cross_tile": 0,
        "four_tile": 0,
        "multi_step": 0,
        "nogo": 0,
        "nogo_stress": 0,
        "overrides": 0,
        "point_query": 0,
        "roundtrip": 0,
        "timode": 0,
    }
    for r in routes:
        category_counts[r["category"]] = category_counts.get(r["category"], 0) + 1
        profile_counts[r["profile"]] = profile_counts.get(r["profile"], 0) + 1
        for t in r["tiles"]:
            tile_counts[t] = tile_counts.get(t, 0) + 1
        format_counts[r["format"]] = format_counts.get(r["format"], 0) + 1
        feat = r["features"]
        if feat["nogo"]:
            feature_counts["nogo"] += 1
        if feat["roundtrip"]:
            feature_counts["roundtrip"] += 1
        if feat["alternative_index"] is not None:
            feature_counts["alternative"] += 1
        if feat["timode"] is not None:
            feature_counts["timode"] += 1
        if feat["overrides"]:
            feature_counts["overrides"] += 1
        if feat["point_query"]:
            feature_counts["point_query"] += 1
        if "nogo_stress" in r["tags"]:
            feature_counts["nogo_stress"] += 1
        if r["category"] == "multi_step":
            feature_counts["multi_step"] += 1
        if "cross_tile" in r["tags"]:
            feature_counts["cross_tile"] += 1
        if len(r["tiles"]) >= 4:
            feature_counts["four_tile"] += 1
    return {
        "total_routes": len(routes),
        "category_counts": dict(sorted(category_counts.items())),
        "profile_counts": dict(sorted(profile_counts.items())),
        "tile_counts": dict(sorted(tile_counts.items())),
        "format_counts": dict(sorted(format_counts.items())),
        "feature_counts": dict(sorted(feature_counts.items())),
        "preset_counts": {name: presets[name]["count"] for name in sorted(presets)},
    }


def _parse_coord_string(lonlats: str) -> list[tuple[float, float]]:
    coords: list[tuple[float, float]] = []
    for part in lonlats.split("|"):
        fields = part.split(",")
        if len(fields) < 2:
            raise ValueError(f"malformed waypoint `{part}`")
        coords.append((float(fields[0]), float(fields[1])))
    return coords


def validate_suite(suite: dict[str, Any]) -> None:
    errors: list[str] = []
    routes = suite["routes"]
    if suite.get("schema_version") != 1:
        errors.append("schema_version must remain 1")
    if suite.get("schema_revision") != SCHEMA_REVISION:
        errors.append(f"schema_revision must be {SCHEMA_REVISION}")
    if suite.get("required_tiles") != REQUIRED_TILES:
        errors.append("required_tiles mismatch")
    if suite.get("profiles") != ALL_PROFILES:
        errors.append("profiles list must match ALL_PROFILES")
    if len(ALL_PROFILES) != 15:
        errors.append(f"expected 15 standard profiles, got {len(ALL_PROFILES)}")

    seen_ids: set[str] = set()
    seen_sigs: set[tuple[str, str, tuple[tuple[str, str], ...]]] = set()
    seen_categories: set[str] = set()
    seen_profiles: set[str] = set()
    nogo_stress_count = 0

    for r in routes:
        rid = r["id"]
        if rid in seen_ids:
            errors.append(f"duplicate id: {rid}")
        seen_ids.add(rid)
        seen_categories.add(r["category"])
        seen_profiles.add(r["profile"])
        if r["profile"] not in ALL_PROFILES:
            errors.append(f"{rid}: unknown profile {r['profile']}")
        sig = (r["lonlats"], r["profile"], tuple(sorted(r["params"].items())))
        if sig in seen_sigs:
            errors.append(f"duplicate signature: {rid}")
        seen_sigs.add(sig)
        try:
            coords = _parse_coord_string(r["lonlats"])
        except Exception as exc:  # noqa: BLE001 - validation error reporting
            errors.append(f"{rid}: {exc}")
            continue
        if r.get("waypoints") != len(coords):
            errors.append(f"{rid}: waypoint count mismatch")
        for lon, lat in coords:
            inside = any(
                b["min_lon"] <= lon < b["max_lon"] and b["min_lat"] <= lat < b["max_lat"]
                for b in TILE_BOUNDS.values()
            )
            if not inside:
                errors.append(f"{rid}: coordinate ({lon},{lat}) outside required tiles")
        expected_tiles = sorted({tile_name(lon, lat) for lon, lat in coords})
        if r.get("tiles") != expected_tiles:
            errors.append(f"{rid}: tiles field {r.get('tiles')} != {expected_tiles}")
        tile_tags = sorted(t[len("tile:") :] for t in r["tags"] if t.startswith("tile:"))
        if tile_tags != sorted(expected_tiles):
            errors.append(f"{rid}: tile tags {tile_tags} not synced with route tiles {expected_tiles}")
        if "seam_4tile" in r["tags"] and len(expected_tiles) < 4:
            errors.append(f"{rid}: seam_4tile tag on route touching only {len(expected_tiles)} tiles")
        if r.get("engine_mode") != engine_mode_name(r["params"]):
            errors.append(f"{rid}: engine_mode mismatch")
        if r.get("format") != r["params"].get("format", "geojson").lower():
            errors.append(f"{rid}: format mismatch")
        if r.get("features") != route_features(r["params"], r["engine_mode"]):
            errors.append(f"{rid}: features mismatch")
        if "nogo_stress" in r["tags"]:
            nogo_stress_count += 1
            if r["category"] != "nogos":
                errors.append(f"{rid}: nogo_stress tag outside nogos category")
            if not r["features"]["nogo"]:
                errors.append(f"{rid}: nogo_stress route missing nogo params")

        # BRouter parser limits for nogo params
        circles = [p for p in r["params"].get("nogos", "").split("|") if p.strip()]
        if len(circles) > MAX_NOGO_CIRCLES:
            errors.append(f"{rid}: {len(circles)} nogo circles exceeds {MAX_NOGO_CIRCLES}")
        for c in circles:
            fields = [f.strip() for f in c.split(",")]
            if len(fields) not in (3, 4):
                errors.append(f"{rid}: malformed nogo circle `{c}`")
                continue
            radius = float(fields[2])
            if not (0.0 <= radius <= 500000.0):
                errors.append(f"{rid}: invalid nogo radius {radius}")
            weight = float(fields[3]) if len(fields) == 4 else -1.0
            if weight < 0.0:
                clon, clat = float(fields[0]), float(fields[1])
                for index in (0, len(coords) - 1):
                    if haversine_m(coords[index][0], coords[index][1], clon, clat) <= radius:
                        errors.append(f"{rid}: endpoint {index} inside hard nogo circle `{c}`")
        for key in ("polygons", "polylines"):
            shapes = [p for p in r["params"].get(key, "").split("|") if p.strip()]
            if len(shapes) > MAX_NOGO_SHAPES:
                errors.append(f"{rid}: {len(shapes)} {key} exceeds {MAX_NOGO_SHAPES}")
            total_vertices = 0
            for shape in shapes:
                tokens = [t.strip() for t in shape.split(",") if t.strip()]
                for tok in tokens:
                    float(tok)
                if len(tokens) % 2 == 0:
                    n_pts = len(tokens) // 2
                else:
                    n_pts = (len(tokens) - 1) // 2
                total_vertices += n_pts
            if total_vertices > MAX_NOGO_SHAPE_VERTICES:
                errors.append(
                    f"{rid}: {total_vertices} {key} vertices exceeds {MAX_NOGO_SHAPE_VERTICES}"
                )

    if seen_categories != set(CATEGORIES):
        errors.append(f"missing categories: {sorted(set(CATEGORIES) - seen_categories)}")
    if seen_profiles != set(ALL_PROFILES):
        errors.append(f"missing profiles: {sorted(set(ALL_PROFILES) - seen_profiles)}")
    if nogo_stress_count == 0:
        errors.append("no nogo_stress routes generated")

    presets = suite.get("presets", {})
    route_ids = {r["id"] for r in routes}
    route_map = {r["id"]: r for r in routes}
    for name in ("smoke", "quick", "medium", "full"):
        if name not in presets:
            errors.append(f"missing preset {name}")
            continue
        entry = presets[name]
        pids = entry["route_ids"]
        if len(pids) != entry["count"]:
            errors.append(f"preset {name}: count mismatch")
        if len(set(pids)) != len(pids):
            errors.append(f"preset {name}: duplicate route ids")
        missing = [pid for pid in pids if pid not in route_ids]
        if missing:
            errors.append(f"preset {name}: {len(missing)} unknown route ids")
            continue
        cov = _preset_coverage(routes, set(pids))
        if set(cov["categories"]) != set(CATEGORIES):
            errors.append(f"preset {name}: missing categories {sorted(set(CATEGORIES) - set(cov['categories']))}")
        if set(cov["profiles"]) != set(ALL_PROFILES):
            errors.append(f"preset {name}: missing profiles {sorted(set(ALL_PROFILES) - set(cov['profiles']))}")
        if set(cov["tiles"]) != set(REQUIRED_TILES):
            errors.append(f"preset {name}: missing tiles {sorted(set(REQUIRED_TILES) - set(cov['tiles']))}")
        if set(cov["formats"]) != set(ALL_FORMATS):
            errors.append(f"preset {name}: missing formats {sorted(set(ALL_FORMATS) - set(cov['formats']))}")
        if set(cov["engine_modes"]) != set(ALL_ENGINE_MODES):
            errors.append(f"preset {name}: missing engine modes {sorted(set(ALL_ENGINE_MODES) - set(cov['engine_modes']))}")
        if name in ("smoke", "quick"):
            if not any("nogo_stress" in route_map[pid]["tags"] for pid in pids):
                errors.append(f"preset {name}: missing nogo_stress coverage")
    for r in routes:
        if not isinstance(r.get("presets"), list):
            errors.append(f"{r['id']}: presets must be a list")
        else:
            for pname in r["presets"]:
                if pname not in presets or r["id"] not in presets[pname]["route_ids"]:
                    errors.append(f"{r['id']}: presets field mismatch for {pname}")

    if errors:
        raise ValueError("suite validation failed:\n  " + "\n  ".join(errors[:100]))


def _strip_calibrated(suite: dict[str, Any]) -> dict[str, Any]:
    stripped = copy.deepcopy(suite)
    for route in stripped.get("routes", []):
        if isinstance(route, dict):
            route.pop("expected", None)
    return stripped


def _first_diff(a: Any, b: Any, path: str = "$") -> str | None:
    if type(a) is not type(b):
        return f"{path}: type {type(a).__name__} != {type(b).__name__}"
    if isinstance(a, dict):
        for key in sorted(set(a) | set(b)):
            if key not in a:
                return f"{path}.{key}: only in target"
            if key not in b:
                return f"{path}.{key}: only in generated"
            diff = _first_diff(a[key], b[key], f"{path}.{key}")
            if diff:
                return diff
        return None
    if isinstance(a, list):
        if len(a) != len(b):
            return f"{path}: list length {len(a)} != {len(b)}"
        for idx, (x, y) in enumerate(zip(a, b, strict=True)):
            diff = _first_diff(x, y, f"{path}[{idx}]")
            if diff:
                return diff
        return None
    if a != b:
        return f"{path}: {a!r} != {b!r}"
    return None


def print_summary(suite: dict[str, Any]) -> None:
    routes = suite["routes"]
    meta = suite["metadata"]
    print(f"Suite: {suite['name']} (schema v{suite['schema_version']} rev {suite['schema_revision']})")
    print(f"Generator: {suite['generator']}")
    print(f"Total routes: {meta['total_routes']}")
    print("\nBy category:")
    for k, v in meta["category_counts"].items():
        print(f"  {k:<22} {v:>4}")
    print("\nBy profile:")
    for k, v in meta["profile_counts"].items():
        print(f"  {k:<28} {v:>4}")
    print("\nBy tile:")
    for k, v in meta["tile_counts"].items():
        print(f"  {k:<10} {v:>4}")
    print("\nBy format:")
    for k, v in meta["format_counts"].items():
        print(f"  {k:<10} {v:>4}")
    print("\nFeature counts:")
    for k, v in meta["feature_counts"].items():
        print(f"  {k:<22} {v:>4}")
    print("\nPresets:")
    for name, p in suite["presets"].items():
        cov = p["coverage"]
        aliases = f" aliases={p['aliases']}" if p.get("aliases") else ""
        all_flag = " all=true" if p.get("all") else ""
        print(f"  {name:<8} {p['count']:>4} routes{aliases}{all_flag}")
        print(
            "    coverage: "
            f"categories={len(cov['categories'])}/{len(CATEGORIES)} "
            f"profiles={len(cov['profiles'])}/{len(ALL_PROFILES)} "
            f"tiles={len(cov['tiles'])}/{len(REQUIRED_TILES)} "
            f"formats={len(cov['formats'])}/{len(ALL_FORMATS)} "
            f"engine_modes={len(cov['engine_modes'])}/{len(ALL_ENGINE_MODES)}"
        )
        if name in ("smoke", "quick"):
            ids = set(p["route_ids"])
            nogo_stress = sum(
                1 for r in routes if r["id"] in ids and "nogo_stress" in r["tags"]
            )
            print(f"    nogo_stress={nogo_stress}")


def apply_preserved_expected(suite: dict[str, Any], source_path: Path) -> int:
    source = json.loads(source_path.read_text(encoding="utf-8"))
    expected_by_id = {
        r["id"]: r["expected"]
        for r in source.get("routes", [])
        if isinstance(r, dict) and r.get("id") and isinstance(r.get("expected"), dict)
    }
    copied = 0
    for route in suite["routes"]:
        if route["id"] in expected_by_id:
            route["expected"] = copy.deepcopy(expected_by_id[route["id"]])
            copied += 1
    return copied


def main(argv: list[str] | None = None) -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--out",
        type=Path,
        default=None,
        help=f"Output path (default: {DEFAULT_OUT_PATH})",
    )
    parser.add_argument(
        "--seed",
        type=int,
        default=DEFAULT_SEED,
        help=f"Deterministic seed (default: {DEFAULT_SEED})",
    )
    parser.add_argument(
        "--preserve-expected-from",
        type=Path,
        default=None,
        help="Copy calibrated `expected` bounds from an existing suite for matching route IDs",
    )
    parser.add_argument(
        "--check",
        type=Path,
        default=None,
        help="Verify an existing suite matches generated output on all non-calibrated fields",
    )
    parser.add_argument(
        "--summary",
        action="store_true",
        help="Print counts and preset coverage (without writing unless --out is given)",
    )
    args = parser.parse_args(argv)

    try:
        suite = build_suite(seed=args.seed)
        if args.check is not None:
            existing = json.loads(args.check.read_text(encoding="utf-8"))
            diff = _first_diff(_strip_calibrated(existing), _strip_calibrated(suite))
            if diff is not None:
                print(f"DRIFT detected vs {args.check}: {diff}", file=sys.stderr)
                sys.exit(1)
            print(
                f"OK: {args.check} matches generated output on all non-calibrated fields "
                f"({len(suite['routes'])} routes)."
            )
            return

        preserve_count = 0
        if args.preserve_expected_from is not None:
            preserve_count = apply_preserved_expected(suite, args.preserve_expected_from)
        validate_suite(suite)
    except (OSError, json.JSONDecodeError, ValueError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        sys.exit(1)

    out_explicit = args.out is not None
    out_path = args.out if args.out is not None else DEFAULT_OUT_PATH
    should_write = out_explicit or not args.summary
    if should_write:
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(suite, indent=2) + "\n", encoding="utf-8")
        extra = (
            f" (preserved calibrated expected for {preserve_count} matching route IDs)"
            if args.preserve_expected_from is not None
            else ""
        )
        print(f"Generated {len(suite['routes'])} unique routes -> {out_path}{extra}")

    if args.summary:
        if should_write:
            print()
        print_summary(suite)
    elif should_write:
        meta = suite["metadata"]
        print("\nBy category:")
        for k, v in meta["category_counts"].items():
            print(f"  {k:<22} {v:>4}")
        print("\nBy profile:")
        for k, v in meta["profile_counts"].items():
            print(f"  {k:<28} {v:>4}")
        print("\nPresets:")
        for name, preset in suite["presets"].items():
            print(f"  {name:<8} {preset['count']:>4} routes")


if __name__ == "__main__":
    main()
