//! Checks profile evaluation against a second, deliberately simple evaluator.
//!
//! The reference shares no parser, syntax tree or bytecode with the crate: it splits the profile
//! text into words, keeps variables by name and walks the words again for every way and node,
//! computing all branches and simplifying nothing. It follows the Java original
//! (`btools.expressions`), except where the crate knowingly differs, and then it follows the crate:
//! - `key=|a` matches unset as well as `a` (Java drops empty alternatives);
//! - `and`/`or` with a constant operand give 0 or 1 (Java gives the other operand);
//! - dividing by zero while routing gives infinity (Java throws);
//! - `v:` with an unknown key is NaN; lookup values below 1000 are table entries (Java: 900);
//! - `#` ends a word, so it starts a comment even without a space before it;
//! - the built-ins `minspeed`, `maxspeed_explicit` and the node's `maxspeed` do not exist in Java;
//! - overrides may be written `true`/`false`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use brouter_codec::TagValueValidator;
use brouter_expressions::parser::CompiledProfile;
use brouter_expressions::{
    ExprError, LookupMetadata, LookupTable, NodeBuiltins, NodeEvaluator, WayBuiltins, WayEvaluator,
};

/// Every way built-in the crate returns, by its name in profiles.
#[rustfmt::skip]
fn way_fields(w: WayBuiltins) -> [(&'static str, f32); 22] {
    [
        ("costfactor", w.cost_factor), ("turncost", w.turn_cost),
        ("uphillcostfactor", w.uphill_cost_factor), ("downhillcostfactor", w.downhill_cost_factor),
        ("initialcost", w.initial_cost), ("nodeaccessgranted", w.node_access_granted),
        ("initialclassifier", w.initial_classifier), ("trafficsourcedensity", w.traffic_source_density),
        ("istrafficbackbone", w.is_traffic_backbone), ("priorityclassifier", w.priority_classifier),
        ("classifiermask", w.classifier_mask), ("maxspeed", w.max_speed),
        ("uphillcost", w.uphill_cost), ("downhillcost", w.downhill_cost),
        ("uphillcutoff", w.uphill_cutoff), ("downhillcutoff", w.downhill_cutoff),
        ("uphillmaxslope", w.uphill_max_slope), ("downhillmaxslope", w.downhill_max_slope),
        ("uphillmaxslopecost", w.uphill_max_slope_cost),
        ("downhillmaxslopecost", w.downhill_max_slope_cost),
        ("minspeed", w.min_speed), ("maxspeed_explicit", w.max_speed_explicit),
    ]
}

fn way_names() -> [&'static str; 22] {
    way_fields(WayBuiltins::default()).map(|(name, _)| name)
}

type Vars = HashMap<String, f32>;

/// The words of one context, and the values they are currently evaluated with.
struct Walk<'a> {
    words: std::slice::Iter<'a, &'a str>,
    table: &'a LookupTable,
    tags: &'a [i32],
    vars: &'a mut Vars,
    way: &'a Vars,
    assigning: &'a str,
}

impl<'a> Walk<'a> {
    fn word(&mut self) -> &'a str {
        self.words.next().expect("unexpected end of profile")
    }

    fn value(&mut self) -> f32 {
        let truth = |b: bool| f32::from(u8::from(b));
        let word = self.word();
        match word {
            "(" => {
                let v = self.value();
                assert_eq!(self.word(), ")");
                v
            }
            "not" => truth(self.value() == 0.0),
            "if" | "switch" => {
                let condition = self.value();
                if word == "if" {
                    assert_eq!(self.word(), "then");
                }
                let yes = self.value();
                if word == "if" {
                    assert_eq!(self.word(), "else");
                }
                let no = self.value();
                if condition != 0.0 { yes } else { no }
            }
            "or" | "and" | "xor" | "add" | "sub" | "multiply" | "divide" | "max" | "min"
            | "equal" | "greater" | "lesser" => {
                let (a, b) = (self.value(), self.value());
                match word {
                    "or" => truth(a != 0.0 || b != 0.0),
                    "and" => truth(a != 0.0 && b != 0.0),
                    "xor" => truth((a != 0.0) != (b != 0.0)),
                    "add" => a + b,
                    "sub" => a - b,
                    "multiply" => a * b,
                    "divide" if b == 0.0 => f32::INFINITY,
                    "divide" => a / b,
                    "max" => [b, a][usize::from(a > b)],
                    "min" => [b, a][usize::from(a < b)],
                    "equal" => truth(a == b),
                    "greater" => truth(a > b),
                    _ => truth(a < b),
                }
            }
            _ => self.leaf(word),
        }
    }

    fn leaf(&mut self, word: &str) -> f32 {
        let key = |name: &str| (0..self.table.len()).find(|&i| self.table.name(i) == name);
        if let Some((name, list)) = word.split_once('=') {
            let n = key(name).expect("unknown key");
            let index = |v: &str| self.table.values(n).iter().position(|x| x.primary == v);
            let hit = list
                .split('|')
                .any(|v| index(v).expect("unknown value") as i32 == self.tags[n]);
            f32::from(u8::from(hit))
        } else if let Some(name) = word.strip_prefix("v:") {
            let Some(n) = key(name) else { return f32::NAN };
            match self.tags[n] {
                0 => f32::NAN,
                d if d < 1000 => {
                    let text = &self.table.values(n)[d as usize].primary;
                    text.parse().unwrap_or(0.0)
                }
                d => (d - 1000) as f32 / 100.0,
            }
        } else if let Some(name) = word.strip_prefix("way:") {
            self.way.get(name).copied().unwrap_or(0.0)
        } else if let Some(&v) = self.vars.get(word) {
            v
        } else if word == "true" || word == "false" {
            f32::from(u8::from(word == "true"))
        } else if word == self.assigning {
            0.0
        } else {
            word.parse()
                .unwrap_or_else(|_| panic!("unknown word {word}"))
        }
    }
}

/// Runs all assignments of one context. Names in `keep` were overridden and keep their value once.
fn run(
    words: &[&str],
    table: &LookupTable,
    tags: &[i32],
    vars: &mut Vars,
    way: &Vars,
    keep: &mut HashSet<String>,
) {
    let mut walk = Walk {
        words: words.iter(),
        table,
        tags,
        vars,
        way,
        assigning: "",
    };
    while let Some(&first) = walk.words.next() {
        assert_eq!(first, "assign");
        walk.assigning = walk.word();
        if walk.words.as_slice().first() == Some(&"=") {
            walk.word();
        }
        let value = walk.value();
        if !keep.remove(walk.assigning) {
            walk.vars.insert(walk.assigning.to_owned(), value);
        }
    }
}

fn words_of<'a>(source: &'a str, context: &str) -> Vec<&'a str> {
    let mut inside = false;
    let lines = source.split(['\n', '\r']);
    let words = lines.flat_map(|l| l.split('#').next().unwrap_or("").split_whitespace());
    words
        .filter(|w| {
            if let Some(name) = w.strip_prefix("---context:") {
                inside = name == context;
                return false;
            }
            inside && !w.starts_with("---model:")
        })
        .collect()
}

/// One profile, compiled by the crate and split into words for the reference.
struct Case<'a> {
    name: String,
    profile: Arc<CompiledProfile>,
    way: Vec<&'a str>,
    node: Vec<&'a str>,
    way_globals: Vars,
    node_globals: Vars,
}

impl<'a> Case<'a> {
    /// `None` if a constant in the profile divides by zero, which the crate rejects.
    fn new(
        name: &str,
        source: &'a str,
        lookups: &Arc<LookupMetadata>,
        overrides: &HashMap<String, String>,
    ) -> Option<Self> {
        let compiled =
            CompiledProfile::compile(name, source, Arc::clone(lookups), overrides, false);
        let profile = match compiled {
            Err(ExprError::DivisionByZero) => return None,
            other => Arc::new(other.unwrap_or_else(|e| panic!("{name}: {e}\n{source}"))),
        };
        let global = words_of(source, "global");
        let globals = |table: &LookupTable| {
            let number = |v: &String| match v.as_str() {
                "true" => 1.0,
                "false" => 0.0,
                other => other.parse::<f32>().expect("override"),
            };
            let mut vars: Vars = overrides
                .iter()
                .map(|(k, v)| (k.clone(), number(v)))
                .collect();
            let mut keep = overrides.keys().cloned().collect();
            let unset = table.new_lookup_data();
            run(&global, table, &unset, &mut vars, &Vars::new(), &mut keep);
            vars
        };
        Some(Self {
            name: format!("{name} {overrides:?}"),
            way_globals: globals(&lookups.way),
            node_globals: globals(&lookups.node),
            way: words_of(source, "way"),
            node: words_of(source, "node"),
            profile,
        })
    }

    /// Forward and inverse variables for one way, both starting from what `vars` holds.
    fn walk_way(&self, tags: &[i32], vars: &mut Vars) -> [Vars; 2] {
        let mut tags = tags.to_vec();
        [0, 2].map(|reversed| {
            tags[0] = reversed;
            let table = &self.profile.lookups.way;
            let (none, keep) = (Vars::new(), &mut HashSet::new());
            run(&self.way, table, &tags, vars, &none, keep);
            vars.clone()
        })
    }

    fn walk_node(&self, tags: &[i32], granted: bool, way: &Vars, vars: &mut Vars) -> [f32; 2] {
        let mut tags = tags.to_vec();
        tags[0] = if granted { 2 } else { 0 };
        let table = &self.profile.lookups.node;
        run(&self.node, table, &tags, vars, way, &mut HashSet::new());
        let get = |name: &str, unset| vars.get(name).copied().unwrap_or(unset);
        [get("initialcost", 0.0), get("maxspeed", 999.0)]
    }

    fn check(&self, what: &str, ab: &[u8], table: &LookupTable, pairs: &[(&str, f32, f32)]) {
        for &(name, want, got) in pairs {
            assert!(
                want == got || want.is_nan() && got.is_nan(),
                "{} {what} [{}] {name}: reference {want}, crate {got}",
                self.name,
                table.key_value_description(false, ab),
            );
        }
    }

    fn check_way(&self, what: &str, ab: &[u8], want: &Vars, got: WayBuiltins) {
        let want = way_names().map(|n| want.get(n).copied().unwrap_or(0.0));
        let fields = way_fields(got);
        let pairs: Vec<_> = fields
            .iter()
            .zip(want)
            .map(|(&(n, g), w)| (n, w, g))
            .collect();
        self.check(what, ab, &self.profile.lookups.way, &pairs);
        // The integer divisors the router derives from the elevation costs.
        let divisors = WayBuiltins::from_slice(&want).elevation_divs;
        assert_eq!(divisors, got.elevation_divs, "{} {what}", self.name);
    }

    fn check_node(&self, what: &str, ab: &[u8], want: [f32; 2], got: NodeBuiltins) {
        let pairs = [
            ("initialcost", want[0], got.initial_cost),
            ("maxspeed", want[1], got.max_speed),
        ];
        self.check(what, ab, &self.profile.lookups.node, &pairs);
    }

    /// Random ways and nodes through long-lived evaluators, or fresh ones if order matters.
    fn compare(&self, rng: &mut Rng, samples: usize) {
        let lookups = &self.profile.lookups;
        let way_keys = mentioned(&self.way, &lookups.way);
        let node_keys = mentioned(&self.node, &lookups.node);
        let mut way_eval = WayEvaluator::new(Arc::clone(&self.profile));
        let mut node_eval = NodeEvaluator::new(Arc::clone(&self.profile));
        let (mut way_vars, mut node_vars) = (self.way_globals.clone(), self.node_globals.clone());
        for _ in 0..samples {
            if self.profile.depends_on_order() {
                way_eval = WayEvaluator::new(Arc::clone(&self.profile));
                node_eval = NodeEvaluator::new(Arc::clone(&self.profile));
                (way_vars, node_vars) = (self.way_globals.clone(), self.node_globals.clone());
            }
            let tags = random_tags(rng, &lookups.way, &way_keys);
            let ab = lookups.way.encode(&tags).unwrap_or_default();
            let want = self.walk_way(&tags, &mut way_vars);
            self.check_way("forward", &ab, &want[0], way_eval.evaluate(false, &ab));
            self.check_way("inverse", &ab, &want[1], way_eval.evaluate(true, &ab));

            let inverse = rng.below(2);
            way_eval.evaluate(inverse == 1, &ab);
            let outputs = way_eval.current_outputs();
            let tags = random_tags(rng, &lookups.node, &node_keys);
            let ab = lookups.node.encode(&tags).unwrap_or_default();
            for granted in [false, true] {
                let want = self.walk_node(&tags, granted, &want[inverse], &mut node_vars);
                let got = node_eval.evaluate(granted, &ab, Some(outputs));
                let what = format!("node granted={granted} way inverse={inverse}");
                self.check_node(&what, &ab, want, got);
            }
        }
    }
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) % n as u64) as usize
    }

    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len())]
    }
}

/// Keys (with the values asked for) that the words test or read.
fn mentioned(words: &[&str], table: &LookupTable) -> Vec<(usize, Vec<i32>)> {
    let found = words.iter().filter_map(|word| {
        let (name, list) = match word.strip_prefix("v:") {
            Some(name) => (name, ""),
            None => word.split_once('=')?,
        };
        let n = table.name_idx(name).filter(|&n| n > 0)?;
        let values = list.split('|').filter_map(|v| table.value_idx(n, v));
        Some((n, values.map(|v| v as i32).collect()))
    });
    found.collect()
}

fn random_tags(rng: &mut Rng, table: &LookupTable, keys: &[(usize, Vec<i32>)]) -> Vec<i32> {
    const ODD: [&str; 10] = [
        "0", "-1", "3.5", "30 mph", "1'6\"", "2,5", "150 cm", "1e9", "12-14", "?",
    ];
    let mut tags = table.new_lookup_data();
    let highway = table.name_idx("highway").expect("highway");
    for i in 0..rng.below(14) {
        let (key, asked) = match keys.len() {
            n if n > 0 && rng.below(8) > 0 => {
                let (key, asked) = &keys[rng.below(n)];
                (*key, asked.as_slice())
            }
            _ => (1 + rng.below(table.len() - 1), [].as_slice()),
        };
        let key = if i == 0 { highway } else { key };
        let count = table.values(key).len();
        match rng.below(10) {
            0 => table.add_tag_to_data(table.name(key), rng.pick(&ODD), &mut tags),
            // A number stored directly, as a `*` key would give it.
            1 => tags[key] = 1000 + rng.pick(&[0, 1, 50, 350, 5000, 100_000]),
            2..=5 if i > 0 && !asked.is_empty() => tags[key] = rng.pick(asked),
            _ => tags[key] = rng.below(count) as i32,
        }
    }
    tags
}

/// Keys for the generated profiles: one with more than 64 values and one numeric `*` key.
fn small_lookups() -> Arc<LookupMetadata> {
    let mut text = String::from("---context:way\n");
    for key in [
        "highway;1 a b c",
        "surface;1 a b",
        "width;1 *",
        "lanes;1 1 2 3.5",
    ] {
        let (name, values) = key.split_once(' ').expect("key");
        for v in values.split(' ') {
            text += &format!("{name} {v}\n");
        }
    }
    for v in 0..80 {
        text += &format!("ref;1 {v}\n");
    }
    let node = text.replace("---context:way", "---context:node");
    Arc::new(LookupMetadata::parse(&(text + &node)).expect("lookups"))
}

/// Text of a random expression over the variables in `names` (`way:` ones included).
fn expression(rng: &mut Rng, names: &[String], depth: usize) -> String {
    let next = |rng: &mut Rng| expression(rng, names, depth + 1);
    if depth < 4 && rng.below(10) < 6 {
        let text = match rng.below(8) {
            0 => format!("not {}", next(rng)),
            1 => format!("if {} then {} else {}", next(rng), next(rng), next(rng)),
            2 => format!("switch {} {} {}", next(rng), next(rng), next(rng)),
            _ => {
                let op = rng.pick(&[
                    "or", "and", "xor", "add", "sub", "multiply", "divide", "max", "min", "equal",
                    "greater", "lesser",
                ]);
                format!("{op} {} {}", next(rng), next(rng))
            }
        };
        return if rng.below(4) == 0 {
            format!("( {text} )")
        } else {
            text
        };
    }
    match rng.below(10) {
        0..=2 => {
            let (key, values): (&str, &[&str]) = rng.pick(&[
                ("highway", &["a", "b", "c", "unknown", ""][..]),
                ("surface", &["a", "b", ""]),
                ("ref", &["0", "5", "60", "61", "62", "63", "70", "79"]),
            ]);
            let mut list = vec![rng.pick(values)];
            for _ in 0..rng.below(3) {
                list.push(rng.pick(values));
            }
            format!("{key}={}", list.join("|"))
        }
        3 => format!("v:{}", rng.pick(&["width", "lanes", "ref", "nothing"])),
        4..=6 if !names.is_empty() => names[rng.below(names.len())].clone(),
        _ => rng
            .pick(&["0", "1", "2", "-1", "0.5", "100", "true", "false"])
            .to_owned(),
    }
}

/// Assignments to `targets` in order; later ones may read, and reassign, earlier ones.
fn assignments(rng: &mut Rng, targets: &[&str], names: &mut Vec<String>) -> String {
    let mut text = String::new();
    for &target in targets {
        let known = names.iter().any(|n| n == target);
        // Now and then a variable reads itself before it has any value.
        if !known && rng.below(30) == 0 {
            names.push(target.to_owned());
        }
        let equals = if rng.below(3) == 0 { "" } else { "= " };
        let value = if rng.below(3) == 0 {
            rng.pick(&["0", "1", "3", "false"]).to_owned()
        } else {
            expression(rng, names, 0)
        };
        text += &format!("assign {target} {equals}{value} # note\n");
        if !names.iter().any(|n| n == target) {
            names.push(target.to_owned());
        }
    }
    text
}

fn random_profile(rng: &mut Rng) -> String {
    let mut globals = Vec::new();
    let mut text = String::from("---context:global\n");
    for _ in 0..1 + rng.below(4) {
        let value = rng.pick(&["0", "1", "2.5", "true", "add g0 1", "not g0"]);
        let value = if globals.is_empty() { "2" } else { value };
        let name = format!("g{}", globals.len());
        text += &format!("assign {name} = {value}\n");
        globals.push(name);
    }

    let locals = ["v0", "v1", "v2", "v3"];
    let mut targets: Vec<&str> = (0..6).map(|_| rng.pick(&locals)).collect();
    targets.extend(way_names().into_iter().filter(|_| rng.below(3) > 0));
    targets.extend(["v0", "costfactor", "priorityclassifier"]);
    let mut names = globals.clone();
    names.push("reversedirection=yes".to_owned());
    text += "---context:way\n";
    text += &assignments(rng, &targets, &mut names);

    // The node context may read any variable the way context assigned.
    let mut names = globals;
    names.push("nodeaccessgranted=yes".to_owned());
    for _ in 0..1 + rng.below(6) {
        let target = rng.pick(&targets);
        names.push(format!("way:{target}"));
    }
    let mut targets: Vec<&str> = (0..3).map(|_| rng.pick(&["n0", "n1"])).collect();
    targets.extend(["initialcost", "maxspeed"].iter().take(1 + rng.below(2)));
    text += "---context:node\n";
    text + &assignments(rng, &targets, &mut names)
}

fn fixtures() -> (Arc<LookupMetadata>, Vec<(String, String)>) {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/profiles2");
    let lookups = LookupMetadata::from_file(format!("{dir}/lookups.dat")).expect("lookups.dat");
    let mut profiles: Vec<(String, String)> = std::fs::read_dir(dir)
        .expect("fixtures")
        .map(|e| e.expect("entry").path())
        .filter(|p| p.extension().is_some_and(|x| x == "brf"))
        .map(|p| {
            let name = p.file_stem().expect("name").to_string_lossy().into_owned();
            (name, std::fs::read_to_string(p).expect("profile"))
        })
        .collect();
    profiles.sort();
    assert!(profiles.len() >= 20);
    (Arc::new(lookups), profiles)
}

#[test]
fn shipped_profiles_match_the_reference() {
    let (lookups, profiles) = fixtures();
    let mut rng = Rng(1);
    for (name, source) in &profiles {
        let case = Case::new(name, source, &lookups, &HashMap::new()).expect("compiles");
        case.compare(&mut rng, 250);
    }
}

#[test]
fn generated_profiles_match_the_reference() {
    let lookups = small_lookups();
    let mut rng = Rng(2);
    let mut compared = 0;
    for i in 0..1500 {
        let source = random_profile(&mut rng);
        let name = format!("generated {i}");
        if let Some(case) = Case::new(&name, &source, &lookups, &HashMap::new()) {
            // The source is only printed if something differs.
            let seed = rng.0;
            let run = std::panic::AssertUnwindSafe(|| case.compare(&mut Rng(seed), 30));
            if let Err(failure) = std::panic::catch_unwind(run) {
                eprintln!("{source}");
                std::panic::resume_unwind(failure);
            }
            compared += 1;
        }
    }
    assert!(compared > 500, "only {compared} profiles compiled");
}

#[test]
fn overridden_parameters_match_the_reference() {
    let (lookups, profiles) = fixtures();
    let mut rng = Rng(3);
    for (name, source) in &profiles {
        let global = words_of(source, "global");
        let assigns = global.windows(2).filter(|w| w[0] == "assign");
        let params: Vec<&str> = assigns.map(|w| w[1]).collect();
        if params.is_empty() {
            continue;
        }
        for _ in 0..8 {
            let overrides: HashMap<String, String> = (0..1 + rng.below(5))
                .map(|_| {
                    let value = rng.pick(&["0", "1", "2", "3", "true", "false", "0.5", "45"]);
                    (rng.pick(&params).to_owned(), value.to_owned())
                })
                .collect();
            if let Some(case) = Case::new(name, source, &lookups, &overrides) {
                case.compare(&mut rng, 20);
            }
        }
    }
}

/// Small profile whose results tell all ways apart. The node reads four independent way values.
const SMALL: &str = "
---context:way
assign costfactor = add v:width switch highway=a 1 2
assign turncost = surface=a
assign initialcost = highway=b|c
assign priorityclassifier = add v:lanes reversedirection=yes
assign uphillcost = v:ref
---context:node
assign initialcost = add v:width add way:turncost add multiply 10 way:initialcost
    add multiply 100 way:priorityclassifier multiply 1000 way:uphillcost
assign maxspeed = add v:lanes nodeaccessgranted=yes
";

/// The same way context with a node context that reads nothing from the way.
fn without_way_values() -> String {
    let way = SMALL.split("---context:node").next().expect("way");
    format!("{way}---context:node\nassign initialcost = add v:width highway=a\n")
}

/// Way number `i`, unique per number. `ab` is the same for equal tags.
fn numbered(table: &LookupTable, i: usize) -> (Vec<i32>, Vec<u8>) {
    let mut tags = table.new_lookup_data();
    let mut set = |key: &str, v: usize| tags[table.name_idx(key).expect("key")] = v as i32;
    set("width", 1000 + i);
    set("highway", i % 5);
    set("surface", i % 3);
    set("lanes", i / 3 % 4);
    set("ref", i / 7 % 6);
    let ab = table.encode(&tags).expect("not empty");
    (tags, ab)
}

/// Random calls on two evaluators sharing a profile; `ways` are the way numbers in use.
fn random_calls(
    case: &Case,
    rng: &mut Rng,
    way_evals: &mut [WayEvaluator; 2],
    node_evals: &mut [NodeEvaluator; 2],
    ways: &[usize],
    kept: &mut HashMap<usize, Arc<[u8]>>,
    generation: usize,
) {
    let lookups = &case.profile.lookups;
    for _ in 0..1500 {
        let (e, inverse, pick) = (rng.below(2), rng.below(2), rng.below(ways.len()));
        let way = ways[pick];
        let (tags, fresh) = numbered(&lookups.way, way);
        // Passing the kept allocation itself exercises the lookup by address.
        let ab: &[u8] = match kept.get(&way) {
            Some(shared) if rng.below(2) == 0 => shared,
            _ => &fresh,
        };
        let want = case.walk_way(&tags, &mut case.way_globals.clone());
        let id = Some(pick as u32);
        let got = match rng.below(5) {
            0 => {
                kept.insert(way, way_evals[e].unify(ab));
                continue;
            }
            1 => way_evals[e].evaluate(inverse == 1, ab),
            2 => match way_evals[e].try_evaluate_by_id_cached(inverse == 1, generation, id) {
                Some(got) => got,
                None => continue,
            },
            _ => way_evals[e].evaluate_by_id(inverse == 1, generation, id, ab),
        };
        let what = format!("way {way} inverse={inverse}");
        case.check_way(&what, ab, &want[inverse], got);

        let node = rng.below(6);
        let (tags, ab) = numbered(&lookups.node, node);
        let granted = rng.below(2) == 1;
        let vars = &mut case.node_globals.clone();
        let want = case.walk_node(&tags, granted, &want[inverse], vars);
        let outputs = Some(way_evals[e].current_outputs());
        let id = Some(node as u32);
        let got = match rng.below(3) {
            0 => node_evals[e].evaluate(granted, &ab, outputs),
            1 => match node_evals[e].try_evaluate_by_id_cached(granted, generation, id, outputs) {
                Some(got) => got,
                None => continue,
            },
            _ => node_evals[e].evaluate_by_id(granted, generation, id, &ab, outputs),
        };
        case.check_node(&format!("way {way} node {node}"), &ab, want, got);
    }
}

/// The node caches drop everything at 16_384 entries. Crosses that line one node at a time and
/// asks the same few nodes, in changing order, after every step.
fn cross_node_limit(case: &Case) {
    let lookups = &case.profile.lookups;
    let mut way_eval = WayEvaluator::new(Arc::clone(&case.profile));
    let mut node_eval = NodeEvaluator::new(Arc::clone(&case.profile));
    let mut asked = Vec::new();
    for way in 0..6 {
        let (tags, ab) = numbered(&lookups.way, way);
        way_eval.evaluate(false, &ab);
        let [want_way, _] = case.walk_way(&tags, &mut case.way_globals.clone());
        for node in 0..6 {
            let (tags, ab) = numbered(&lookups.node, node);
            let vars = &mut case.node_globals.clone();
            let want = case.walk_node(&tags, false, &want_way, vars);
            asked.push((ab, way_eval.current_outputs().to_vec(), want));
        }
    }
    let ask = |node_eval: &mut NodeEvaluator, reverse: bool| {
        for i in 0..asked.len() {
            let (ab, outputs, want) = &asked[if reverse { asked.len() - 1 - i } else { i }];
            let got = node_eval.evaluate(false, ab, Some(outputs));
            case.check_node("near the node cache limit", ab, *want, got);
        }
    };
    let fill = |node_eval: &mut NodeEvaluator, node: usize, value: usize| {
        let (_, ab) = numbered(&lookups.node, node);
        node_eval.evaluate(false, &ab, Some(&[value as f32; 30]));
    };
    ask(&mut node_eval, false);
    (100..16_100).for_each(|i| fill(&mut node_eval, i, 0));
    // Many way values for one node, to empty the cache keyed by them on its own.
    (0..16_384).for_each(|i| fill(&mut node_eval, 100, i + 1000));
    ask(&mut node_eval, false);
    for i in 16_100..16_600 {
        fill(&mut node_eval, i, 0);
        ask(&mut node_eval, i % 2 == 0);
    }
}

#[test]
fn caches_match_the_reference_before_and_after_they_overflow() {
    let lookups = small_lookups();
    // Above every cache limit in `eval.rs`; the largest is 131_072 ways per evaluator.
    const MANY: usize = 140_000;
    for (name, source) in [("small", SMALL.to_owned()), ("pure", without_way_values())] {
        let case = Case::new(name, &source, &lookups, &HashMap::new()).expect("compiles");
        let profile = &case.profile;
        let mut ways = [0, 1].map(|_| WayEvaluator::new(Arc::clone(profile)));
        let mut nodes = [0, 1].map(|_| NodeEvaluator::new(Arc::clone(profile)));
        let mut kept = HashMap::new();
        let mut rng = Rng(4);
        // Some below the 4_096 entries shared between evaluators, some above.
        let old: Vec<usize> = (0..30).chain(5000..5030).collect();
        random_calls(&case, &mut rng, &mut ways, &mut nodes, &old, &mut kept, 1);

        // Fill past every limit, then look at the old ids and bytes again in the same generation.
        for i in 100..100 + MANY {
            let (_, ab) = numbered(&lookups.way, i);
            ways[0].evaluate_by_id(false, 1, Some(i as u32), &ab);
            if i < 100 + 20_000 {
                let (_, node) = numbered(&lookups.node, i);
                nodes[0].evaluate_by_id(false, 1, Some(i as u32), &node, Some(&[]));
            }
        }
        let late: Vec<usize> = old.iter().copied().chain(MANY..MANY + 100).collect();
        random_calls(&case, &mut rng, &mut ways, &mut nodes, &late, &mut kept, 1);
        // A new generation gives the ids other contents.
        let other: Vec<usize> = late.iter().rev().copied().collect();
        random_calls(&case, &mut rng, &mut ways, &mut nodes, &other, &mut kept, 2);
        cross_node_limit(&case);
    }
}
