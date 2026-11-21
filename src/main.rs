#[cfg(target_arch = "x86_64")]
mod block;
mod ids;
use ahash::AHashMap;
mod input;
mod output;

use std::{
    env,
    error::Error,
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

use input::{decimal, files, rows, timestamp, DAY, WEEK};
use rayon::prelude::*;

type Bytes = Box<[u8]>;
type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Default)]
struct People {
    ids: AHashMap<u64, usize>,
    names: Vec<u64>,
    parents: Vec<usize>,
    sizes: Vec<usize>,
    minimum: Vec<usize>,
}

impl People {
    fn intern(&mut self, name: u64) -> usize {
        if let Some(&id) = self.ids.get(&name) {
            return id;
        }
        let id = self.names.len();
        self.ids.insert(name, id);
        self.names.push(name);
        self.parents.push(id);
        self.sizes.push(1);
        self.minimum.push(id);
        id
    }

    fn root(&mut self, mut id: usize) -> usize {
        while self.parents[id] != id {
            self.parents[id] = self.parents[self.parents[id]];
            id = self.parents[id];
        }
        id
    }

    fn join(&mut self, left: u64, right: u64, users: &ids::Ids) {
        let left = self.intern(left);
        let right = self.intern(right);
        let (mut left, mut right) = (self.root(left), self.root(right));
        if left == right {
            return;
        }
        if self.sizes[left] < self.sizes[right] {
            std::mem::swap(&mut left, &mut right);
        }
        self.parents[right] = left;
        self.sizes[left] += self.sizes[right];
        if users
            .compare(
                self.names[self.minimum[right]],
                self.names[self.minimum[left]],
            )
            .is_lt()
        {
            self.minimum[left] = self.minimum[right];
        }
    }

    fn finish(mut self) -> AHashMap<u64, u64> {
        let canonical: Vec<_> = (0..self.names.len())
            .map(|id| {
                let root = self.root(id);
                self.minimum[root]
            })
            .collect();
        self.ids
            .into_iter()
            .filter_map(|(name, id)| {
                (id != canonical[id]).then(|| (name, self.names[canonical[id]]))
            })
            .collect()
    }
}

#[derive(Clone, Copy)]
struct Event {
    time: i64,
    revenue: u32,
    category: u32,
}

#[derive(Clone, Copy)]
struct Click {
    time: i64,
    campaign: usize,
    id: u64,
}

#[derive(Default)]
struct UserDay {
    sessions: i64,
    events: i64,
    revenue: i64,
    single_category: u32,
    category_totals: Vec<(u32, i64)>,
}

#[derive(Clone, Copy, Default)]
struct CampaignDay {
    sessions: i64,
    purchasing: i64,
    revenue: i64,
    assists: i64,
}

#[derive(Clone, Copy)]
struct Candidate {
    id: u64,
    ingest: i64,
    user: u64,
    event: Event,
}

mod dedup;

const SHARDS: usize = 256;
const PARTITIONS_PER_FILE: usize = 8;

fn shard(id: u64) -> usize {
    (id.wrapping_mul(0x9e3779b97f4a7c15) >> 56) as usize
}

fn partitions<T>() -> Vec<Mutex<Vec<T>>> {
    (0..SHARDS).map(|_| Mutex::new(Vec::new())).collect()
}

fn validate_event(
    dates: &mut input::Dates,
    values: [&[u8]; 7],
    ingest: i64,
    window: (i64, i64),
    products: &AHashMap<Bytes, u32>,
    unknown: u32,
) -> Option<Event> {
    let [_, user, time, _, kind, product, price] = values;
    if user.is_empty() || product.is_empty() {
        return None;
    }
    let time = dates.parse(time)?;
    if time < window.0 || time >= window.1 || ingest - time > DAY {
        return None;
    }
    let (revenue, category) = match kind {
        b"view" | b"cart" => (0, 0),
        b"purchase" => {
            let price = decimal(price)?;
            if !(1..=10_000_000).contains(&price) {
                return None;
            }
            (
                price as u32,
                products.get(product).copied().unwrap_or(unknown),
            )
        }
        _ => return None,
    };
    Some(Event {
        time,
        revenue,
        category,
    })
}

// Reused for each person's sliding click window. The dense list allows
// assist credit to visit just the campaigns present in that window.
struct ActiveCampaigns {
    counts: Vec<usize>,
    positions: Vec<usize>,
    ids: Vec<usize>,
}

impl ActiveCampaigns {
    fn new(campaigns: usize) -> Self {
        Self {
            counts: vec![0; campaigns],
            positions: vec![0; campaigns],
            ids: Vec::new(),
        }
    }
    fn add(&mut self, id: usize) {
        if self.counts[id] == 0 {
            self.positions[id] = self.ids.len();
            self.ids.push(id);
        }
        self.counts[id] += 1;
    }
    fn remove(&mut self, id: usize) {
        self.counts[id] -= 1;
        if self.counts[id] == 0 {
            let index = self.positions[id];
            self.ids.swap_remove(index);
            if let Some(&moved) = self.ids.get(index) {
                self.positions[moved] = index;
            }
        }
    }
    fn clear(&mut self) {
        for id in self.ids.drain(..) {
            self.counts[id] = 0;
        }
    }
}

fn summarize(
    events: &mut [Event],
    clicks: &[Click],
    organic: usize,
    active: &mut ActiveCampaigns,
    campaigns: &mut [CampaignDay],
    day_start: i32,
    stride: usize,
) -> Vec<(i32, UserDay)> {
    events.sort_unstable_by_key(|event| event.time);
    let mut user_days = Vec::<(i32, UserDay)>::new();
    active.clear();
    let (mut first, mut next) = (0, 0);
    let mut remaining: &[Event] = events;
    while let Some(start) = remaining.first().map(|event| event.time) {
        let day = start.div_euclid(DAY) as i32;
        if user_days
            .last()
            .is_none_or(|(previous, _)| *previous != day)
        {
            user_days.push((day, UserDay::default()));
        }
        let daily = &mut user_days.last_mut().unwrap().1;
        daily.sessions += 1;
        let mut previous = start;
        let mut revenue = 0_i64;
        let mut count = 0;
        for event in remaining.iter() {
            if event.time - previous > 1_800_000 {
                break;
            }
            previous = event.time;
            count += 1;
            if event.revenue != 0 {
                let price = i64::from(event.revenue);
                if daily.category_totals.is_empty() {
                    if daily.revenue + revenue == 0 {
                        daily.single_category = event.category;
                    } else if event.category != daily.single_category {
                        let prev = daily.revenue + revenue;
                        daily.category_totals.push((daily.single_category, prev));
                        daily.category_totals.push((event.category, price));
                    }
                } else if let Some(entry) = daily
                    .category_totals
                    .iter_mut()
                    .find(|(c, _)| *c == event.category)
                {
                    entry.1 += price;
                } else {
                    daily.category_totals.push((event.category, price));
                }
                revenue += price;
            }
        }
        remaining = &remaining[count..];
        daily.events += count as i64;
        daily.revenue += revenue;

        while next < clicks.len() && clicks[next].time <= start {
            active.add(clicks[next].campaign);
            next += 1;
        }
        while first < next && clicks[first].time < start - WEEK {
            active.remove(clicks[first].campaign);
            first += 1;
        }
        let credited = if first < next {
            clicks[next - 1].campaign
        } else {
            organic
        };
        let day_offset = (day - day_start) as usize;
        let base = day_offset * stride;
        let totals = &mut campaigns[base + credited];
        totals.sessions += 1;
        totals.purchasing += i64::from(revenue > 0);
        totals.revenue += revenue;
        for &campaign in &active.ids {
            campaigns[base + campaign].assists += 1;
        }
    }
    user_days
}

fn load_aliases(data: &std::path::Path, users: &ids::Ids) -> Result<AHashMap<u64, u64>> {
    let mut people = People::default();
    for path in files(&data.join("links"))? {
        for [left, right] in rows(&fs::read(path)?) {
            if !left.is_empty() && !right.is_empty() {
                people.join(users.encode(left), users.encode(right), users);
            }
        }
    }
    Ok(people.finish())
}

fn main() -> Result<()> {
    let started = Instant::now();
    let data = PathBuf::from(env::var_os("DATA_DIR").unwrap_or_else(|| "/data".into()));
    let destination = PathBuf::from(env::var_os("OUTPUT_DIR").unwrap_or_else(|| "/output".into()));
    if let Ok(cpus) = env::var("NCPU") {
        rayon::ThreadPoolBuilder::new()
            .num_threads(cpus.parse()?)
            .build_global()?;
    }
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(data.join("manifest.json"))?)?;
    let bound = |key: &str| -> Result<i64> {
        manifest[key]
            .as_str()
            .and_then(|value| timestamp(value.as_bytes()))
            .ok_or_else(|| format!("invalid manifest field {key}").into())
    };
    let window = (bound("window_start")?, bound("window_end")?);

    let users = ids::Ids::new(b'u');
    let products_raw = fs::read(data.join("products.csv"))?;
    let mut categories: Vec<&[u8]> = rows::<2>(&products_raw)
        .map(|[_, category]| category)
        .collect();
    categories.push(b"unknown");
    categories.sort_unstable();
    categories.dedup();
    let unknown = categories.binary_search(&b"unknown".as_slice()).unwrap() as u32;
    let category_byte_arrays: Vec<parquet::data_type::ByteArray> = categories
        .iter()
        .map(|&cat| parquet::data_type::ByteArray::from(cat))
        .collect();
    let products = rows(&products_raw)
        .map(|[id, category]| {
            (
                id.into(),
                categories.binary_search(&category).unwrap() as u32,
            )
        })
        .collect();
    let campaigns_raw = fs::read(data.join("campaigns.csv"))?;
    let mut campaigns: Vec<(&[u8], &[u8])> = rows(&campaigns_raw)
        .map(|[id, channel]| (id, channel))
        .collect();
    let organic = campaigns.len();
    campaigns.push((b"organic", b"organic"));
    let campaign_ids: AHashMap<&[u8], usize> = campaigns[..organic]
        .iter()
        .enumerate()
        .map(|(index, &(name, _))| (name, index))
        .collect();

    let event_ids = ids::Ids::new(b'e');
    let candidates: Vec<Mutex<Vec<Candidate>>> = partitions();
    let ingest_started = Instant::now();
    let event_paths = files(&data.join("events"))?;
    let (aliases, scanned) = rayon::join(
        || load_aliases(&data, &users),
        || {
            input::scan_chunks_init(
                &event_paths,
                || {
                    (
                        vec![Vec::<Candidate>::new(); SHARDS],
                        input::Dates::default(),
                    )
                },
                |(batches, dates), chunk| {
                    input::visit_rows::<7>(chunk, |values| {
                        if values[0].is_empty() {
                            return;
                        }
                        let Some(ingest) = dates.parse_f1(values[3]) else {
                            return;
                        };
                        let id = event_ids.encode(values[0]);
                        // Invalid winners suppress later copies. No accepted timestamp can
                        // equal i64::MIN under the supported timestamp grammar.
                        let (user, event) =
                            match validate_event(dates, values, ingest, window, &products, unknown)
                            {
                                Some(event) => (users.encode(values[1]), event),
                                None => (
                                    0,
                                    Event {
                                        time: i64::MIN,
                                        revenue: 0,
                                        category: 0,
                                    },
                                ),
                            };
                        batches[shard(id)].push(Candidate {
                            id,
                            ingest,
                            user,
                            event,
                        });
                    });
                    for (batch, dest) in batches.iter_mut().zip(&candidates) {
                        if !batch.is_empty() {
                            dest.lock().unwrap().append(batch);
                        }
                    }
                },
            )
        },
    );
    scanned?;
    let aliases = aliases?;
    let canonical = |id| aliases.get(&id).copied().unwrap_or(id);
    eprintln!("Event scan: {:.2?}", ingest_started.elapsed());
    drop(event_ids);

    let grouping_started = Instant::now();
    let events: Vec<Mutex<Vec<(u64, Event)>>> = partitions();
    candidates.into_par_iter().for_each_init(
        || (vec![Vec::<(u64, Event)>::new(); SHARDS], dedup::DedupState::default()),
        |(batches, dedup_state), partition| {
            let records = partition.into_inner().unwrap();
            dedup_state.winners(&records, |winner| {
                if winner.event.time != i64::MIN {
                    let user = canonical(winner.user);
                    batches[shard(user)].push((user, winner.event));
                }
            });
            for (batch, dest) in batches.iter_mut().zip(&events) {
                if !batch.is_empty() {
                    dest.lock().unwrap().append(batch);
                }
            }
        },
    );
    eprintln!(
        "Deduplication and event grouping: {:.2?}",
        grouping_started.elapsed()
    );

    let click_started = Instant::now();
    let click_ids = ids::Ids::new(b'k');
    let clicks: Vec<Mutex<Vec<(u64, Click)>>> = partitions();
    input::scan_chunks_init(
        &files(&data.join("clicks"))?,
        || (vec![Vec::new(); SHARDS], input::Dates::default()),
        |(batches, dates), chunk| {
            input::visit_rows::<4>(chunk, |[id, user, campaign, time]| {
                if id.is_empty() || user.is_empty() {
                    return;
                }
                let Some(&campaign) = campaign_ids.get(campaign) else {
                    return;
                };
                let Some(time) = dates.parse(time) else {
                    return;
                };
                if !(window.0 - WEEK..window.1).contains(&time) {
                    return;
                }
                let user = canonical(users.encode(user));
                batches[shard(user)].push((
                    user,
                    Click {
                        id: click_ids.encode(id),
                        time,
                        campaign,
                    },
                ));
            });
            for (batch, dest) in batches.iter_mut().zip(&clicks) {
                if !batch.is_empty() {
                    dest.lock().unwrap().append(batch);
                }
            }
        },
    )?;
    eprintln!("Click scanning: {:.2?}", click_started.elapsed());
    let output_started = Instant::now();

    fs::create_dir_all(destination.join("user_daily"))?;
    let pairs: Vec<_> = events
        .into_iter()
        .zip(clicks)
        .map(|(events, clicks)| (events.into_inner().unwrap(), clicks.into_inner().unwrap()))
        .collect();
    let profile = env::var_os("PROFILE_OUTPUT").is_some();
    let session_us = AtomicU64::new(0);
    let row_output_us = AtomicU64::new(0);
    let parquet_us = AtomicU64::new(0);
    let day_start = window.0.div_euclid(DAY) as i32;
    let day_end = if window.1 > window.0 {
        ((window.1 - 1).div_euclid(DAY)) as i32
    } else {
        day_start - 1
    };
    let num_days = ((day_end - day_start + 1).max(0)) as usize;
    let stride = organic + 1;

    let totals: Vec<Vec<CampaignDay>> = pairs
        .into_par_iter()
        .chunks(PARTITIONS_PER_FILE)
        .enumerate()
        .map(|(index, partitions)| -> Result<_> {
            let profile_started = profile.then(Instant::now);
            let mut writing = Duration::ZERO;
            let mut campaign_grid = vec![CampaignDay::default(); num_days * stride];
            let mut active = ActiveCampaigns::new(organic);
            if index != 0 && partitions.iter().all(|(events, _)| events.is_empty()) {
                return Ok(campaign_grid);
            }
            let mut writer = output::UserWriter::new(&destination, index)?;
            if let Some(start) = profile_started {
                writing += start.elapsed();
            }
            let mut slots = AHashMap::<u64, usize>::new();
            let mut people = Vec::<(u64, usize, Vec<Click>)>::new();
            let mut ends = Vec::new();
            let mut sorted = Vec::new();

            for (mut event_records, click_records) in partitions {
                slots.clear();
                people.clear();
                ends.clear();
                sorted.clear();

                for (key, _) in event_records.iter_mut() {
                    let slot = *slots.entry(*key).or_insert_with(|| {
                        people.push((*key, 0, Vec::new()));
                        people.len() - 1
                    });
                    people[slot].1 += 1;
                    *key = slot as u64;
                }
                for (key, click) in click_records {
                    if let Some(&slot) = slots.get(&key) {
                        people[slot].2.push(click);
                    }
                }
                ends.reserve_exact(people.len());
                let mut offset = 0;
                for (_, count, _) in &people {
                    ends.push(offset);
                    offset += count;
                }
                sorted.reserve_exact(offset);
                unsafe {
                    sorted.set_len(offset);
                }

                for (slot, event) in event_records {
                    let cursor = &mut ends[slot as usize];
                    sorted[*cursor] = event;
                    *cursor += 1;
                }
                let mut start = 0;
                for ((user_id, _, mut clicks), end) in people.drain(..).zip(&ends) {
                    let user = users.decode_byte_array(user_id);
                    clicks.sort_unstable_by(|a, b| {
                        a.time
                            .cmp(&b.time)
                            .then_with(|| click_ids.compare(b.id, a.id))
                    });
                    clicks.dedup_by(|a, b| a.id == b.id);
                    let days = summarize(
                        &mut sorted[start..*end],
                        &clicks,
                        organic,
                        &mut active,
                        &mut campaign_grid,
                        day_start,
                        stride,
                    );
                    start = *end;
                    let write_started = profile.then(Instant::now);
                    for (day, daily) in days {
                        let top = if daily.revenue == 0 {
                            None
                        } else if daily.category_totals.is_empty() {
                            Some(category_byte_arrays[daily.single_category as usize].clone())
                        } else {
                            daily
                                .category_totals
                                .iter()
                                .max_by(|(a, x), (b, y)| x.cmp(y).then_with(|| b.cmp(a)))
                                .map(|&(c, _)| category_byte_arrays[c as usize].clone())
                        };
                        writer.push(user.clone(), day, daily, top)?;
                    }
                    if let Some(start) = write_started {
                        writing += start.elapsed();
                    }
                }
            }
            let close_started = profile.then(Instant::now);
            let parquet_time = writer.close()?;
            if let (Some(start), Some(close)) = (profile_started, close_started) {
                writing += close.elapsed();
                session_us.fetch_add(
                    (start.elapsed() - writing).as_micros() as u64,
                    Ordering::Relaxed,
                );
                row_output_us.fetch_add(writing.as_micros() as u64, Ordering::Relaxed);
                parquet_us.fetch_add(parquet_time.as_micros() as u64, Ordering::Relaxed);
            }
            Ok(campaign_grid)
        })
        .collect::<Result<_>>()?;

    let mut combined = vec![CampaignDay::default(); num_days * stride];
    for grid in totals {
        for (dest, src) in combined.iter_mut().zip(&grid) {
            dest.sessions += src.sessions;
            dest.purchasing += src.purchasing;
            dest.revenue += src.revenue;
            dest.assists += src.assists;
        }
    }
    let campaign_started = Instant::now();
    output::write_campaigns(&destination, &campaigns, &combined, day_start, num_days)?;
    if profile {
        eprintln!("Person grouping and session aggregation: {:.3} worker-s; user row preparation: {:.3} worker-s; user Parquet encode/write: {:.3} worker-s; campaign Parquet: {:.2?} elapsed",
            session_us.load(Ordering::Relaxed) as f64 / 1e6,
            (row_output_us.load(Ordering::Relaxed) - parquet_us.load(Ordering::Relaxed)) as f64 / 1e6,
            parquet_us.load(Ordering::Relaxed) as f64 / 1e6, campaign_started.elapsed());
    }
    eprintln!(
        "Sessions, attribution and Parquet output: {:.2?}",
        output_started.elapsed()
    );
    eprintln!("Completed in {:.2?}", started.elapsed());
    Ok(())
}
