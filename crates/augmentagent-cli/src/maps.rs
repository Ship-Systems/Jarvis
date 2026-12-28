//! `augmentagent maps` (#1751): distances, travel times and places for query
//! turns, from Google Maps Platform (Routes and Places). Read-only: nothing is
//! booked, stored or changed.
//!
//! Off until `GOOGLE_MAPS_API_KEY` is set: without it the query preset offers
//! no maps command (`ask_opts`) and these verbs fail. Every lookup is billed
//! to the key's account, so nothing here retries.
//!
//! Queried places are often private. They go to the provider and to stdout,
//! never to a log, and the key travels in a header, never in a URL.

use std::time::Duration;

use anyhow::{bail, Context, Result};
use augmentagent_channel_core::reasoner::MAPS_KEY as KEY;
use serde_json::{json, Value};

const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_DESTINATIONS: usize = 10;
const MAX_RADIUS_M: f64 = 50_000.0;

#[derive(clap::Subcommand, Debug)]
pub enum Op {
    /// Find a place or address: canonical name, address, coordinates. JSON.
    Geocode {
        #[arg(long)]
        query: String,
    },
    /// Distance and travel time from one place to one or more others. JSON.
    Distance {
        #[arg(long)]
        from: String,
        /// Repeat for several destinations, at most 10.
        #[arg(long, required = true)]
        to: Vec<String>,
        #[arg(long, value_enum, default_value = "driving")]
        mode: Mode,
    },
    /// Places of a kind around a place, nearest first. JSON.
    Nearby {
        #[arg(long)]
        near: String,
        /// What to look for: cafe, library, coworking, pharmacy …
        #[arg(long = "type")]
        kind: String,
        /// Meters, at most 50000.
        #[arg(long, default_value_t = 1500.0)]
        radius: f64,
    },
}

#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Driving,
    Walking,
    Transit,
}

impl Mode {
    fn api(self) -> &'static str {
        match self {
            Mode::Driving => "DRIVE",
            Mode::Walking => "WALK",
            Mode::Transit => "TRANSIT",
        }
    }
    fn name(self) -> &'static str {
        match self {
            Mode::Driving => "driving",
            Mode::Walking => "walking",
            Mode::Transit => "transit",
        }
    }
}

struct Client {
    http: reqwest::Client,
    key: String,
    places: String,
    routes: String,
}

struct Place {
    id: String,
    name: String,
    address: String,
    lat: f64,
    lng: f64,
    raw: Value,
}

impl Place {
    fn json(&self) -> Value {
        json!({"name": self.name, "address": self.address, "lat": self.lat, "lng": self.lng, "place_id": self.id})
    }
}

pub async fn run(op: &Op) -> Result<()> {
    let key = augmentagent_channel_core::secret_loader::load_provider_key(KEY).filter(|key| !key.trim().is_empty());
    let Some(key) = key else {
        bail!("maps lookups are not set up ({KEY} is missing). Say so; do not estimate a distance or travel time.");
    };
    let client = Client::new(key, "https://places.googleapis.com", "https://routes.googleapis.com")?;
    println!("{}", serde_json::to_string_pretty(&client.answer(op).await?)?);
    Ok(())
}

impl Client {
    fn new(key: String, places: &str, routes: &str) -> Result<Self> {
        let http = reqwest::Client::builder().timeout(TIMEOUT).build()?;
        Ok(Self { http, key: key.trim().to_string(), places: places.into(), routes: routes.into() })
    }

    async fn answer(&self, op: &Op) -> Result<Value> {
        match op {
            Op::Geocode { query } => {
                let found = self.search(query, None, 3).await?;
                let Some((best, others)) = found.split_first() else { bail!("no place found for that query") };
                let mut out = best.json();
                out["types"] = best.raw["types"].clone();
                // More than one match: the caller may have meant another.
                out["other_matches"] = others.iter().map(Place::json).collect();
                Ok(out)
            }
            Op::Distance { from, to, mode } => self.distance(from, to, *mode).await,
            Op::Nearby { near, kind, radius } => self.nearby(near, kind, *radius).await,
        }
    }

    async fn post(&self, url: String, fields: &str, body: &Value) -> Result<Value> {
        let sent = self
            .http
            .post(url)
            .header("X-Goog-Api-Key", &self.key)
            .header("X-Goog-FieldMask", fields)
            .json(body)
            .send()
            .await;
        const ADVICE: &str = "Say the lookup failed; do not estimate a distance or travel time.";
        // Without the URL: a transport error would print it.
        let response = sent.map_err(|e| anyhow::anyhow!("maps lookup failed: {}. {ADVICE}", e.without_url()))?;
        let status = response.status();
        let text = response.text().await.map_err(|e| anyhow::anyhow!("maps lookup failed: {}. {ADVICE}", e.without_url()))?;
        let reply: Option<Value> = serde_json::from_str(&text).ok();
        if !status.is_success() {
            // The matrix endpoint streams, so its error may come in an array.
            let reply = reply.unwrap_or_default();
            let reason = [&reply["error"]["status"], &reply[0]["error"]["status"]].into_iter().find_map(Value::as_str).unwrap_or("no reason given");
            bail!("maps lookup failed: HTTP {} ({reason}). {ADVICE}", status.as_u16());
        }
        reply.with_context(|| format!("maps lookup failed: the reply was not JSON. {ADVICE}"))
    }

    async fn search(&self, query: &str, around: Option<(&Place, f64)>, limit: usize) -> Result<Vec<Place>> {
        anyhow::ensure!(!query.trim().is_empty(), "an empty place cannot be looked up");
        let mut body = json!({"textQuery": query.trim(), "pageSize": limit});
        let mut fields = "places.id,places.displayName,places.formattedAddress,places.location,places.types".to_string();
        if let Some((center, radius)) = around {
            body["locationBias"] = json!({"circle": {"center": {"latitude": center.lat, "longitude": center.lng}, "radius": radius}});
            fields.push_str(",places.businessStatus,places.currentOpeningHours.openNow,places.currentOpeningHours.weekdayDescriptions");
        }
        let reply = self.post(format!("{}/v1/places:searchText", self.places), &fields, &body).await?;
        let places = reply["places"].as_array().cloned().unwrap_or_default();
        Ok(places
            .into_iter()
            .filter_map(|raw| {
                Some(Place {
                    id: raw["id"].as_str()?.to_string(),
                    name: raw["displayName"]["text"].as_str().unwrap_or_default().to_string(),
                    address: raw["formattedAddress"].as_str().unwrap_or_default().to_string(),
                    lat: raw["location"]["latitude"].as_f64()?,
                    lng: raw["location"]["longitude"].as_f64()?,
                    raw,
                })
            })
            .collect())
    }

    async fn first(&self, query: &str) -> Result<Place> {
        let found = self.search(query, None, 1).await?;
        found.into_iter().next().with_context(|| format!("no place found for {query:?}"))
    }

    /// Both ends are looked up first, so the answer names the places it is
    /// about and a wrong match shows.
    async fn distance(&self, from: &str, to: &[String], mode: Mode) -> Result<Value> {
        anyhow::ensure!(to.len() <= MAX_DESTINATIONS, "at most {MAX_DESTINATIONS} destinations");
        let origin = self.first(from).await?;
        let mut destinations = Vec::new();
        for place in to {
            destinations.push(self.first(place).await?);
        }
        let stop = |place: &Place| json!({"waypoint": {"placeId": place.id}});
        let mut body = json!({
            "origins": [stop(&origin)],
            "destinations": destinations.iter().map(stop).collect::<Vec<_>>(),
            "travelMode": mode.api(),
        });
        // Only driving has live traffic; the API refuses the option otherwise.
        if mode == Mode::Driving {
            body["routingPreference"] = json!("TRAFFIC_AWARE");
        }
        let fields = "destinationIndex,duration,staticDuration,distanceMeters,status,condition";
        let reply = self.post(format!("{}/distanceMatrix/v2:computeRouteMatrix", self.routes), fields, &body).await?;
        let rows = reply.as_array().context("maps lookup failed: unexpected reply")?;
        let results: Vec<Value> = destinations
            .iter()
            .enumerate()
            .map(|(index, place)| {
                // A zero index is left out of the reply.
                let row = rows.iter().find(|row| row["destinationIndex"].as_u64().unwrap_or(0) == index as u64);
                route(place, row.unwrap_or(&Value::Null), mode)
            })
            .collect();
        Ok(json!({"from": origin.json(), "mode": mode.name(), "source": "Google Maps", "results": results}))
    }

    async fn nearby(&self, near: &str, kind: &str, radius: f64) -> Result<Value> {
        anyhow::ensure!(radius > 0.0 && radius <= MAX_RADIUS_M, "--radius is 1 to {MAX_RADIUS_M} meters");
        let center = self.first(near).await?;
        let mut found: Vec<(f64, Place)> = self
            .search(kind, Some((&center, radius)), 20)
            .await?
            .into_iter()
            .map(|place| (straight_line_m(&center, &place), place))
            // The search only prefers the circle.
            .filter(|(meters, place)| *meters <= radius && place.raw["businessStatus"] != "CLOSED_PERMANENTLY")
            .collect();
        found.sort_by(|a, b| a.0.total_cmp(&b.0));
        let places: Vec<Value> = found
            .iter()
            .map(|(meters, place)| {
                let mut out = place.json();
                out["straight_line_meters"] = json!(meters.round());
                // Null when the provider lists no hours.
                out["open_now"] = place.raw["currentOpeningHours"]["openNow"].clone();
                out["hours"] = place.raw["currentOpeningHours"]["weekdayDescriptions"].clone();
                out
            })
            .collect();
        Ok(json!({"near": center.json(), "source": "Google Maps", "places": places}))
    }
}

/// One destination's answer. `duration_is_live` says whether the time takes
/// current traffic into account.
fn route(place: &Place, row: &Value, mode: Mode) -> Value {
    let minutes = |field: &str| {
        let seconds = row[field].as_str()?.strip_suffix('s')?.parse::<f64>().ok()?;
        Some((seconds / 60.0).round())
    };
    let mut out = json!({"to": place.json()});
    let (Some(meters), Some(time), true) = (row["distanceMeters"].as_f64(), minutes("duration"), row["condition"] == "ROUTE_EXISTS") else {
        out["error"] = json!("no route found; do not estimate one");
        return out;
    };
    out["distance_km"] = json!((meters / 100.0).round() / 10.0);
    out["distance_miles"] = json!((meters / 160.9344).round() / 10.0);
    out["duration_minutes"] = json!(time);
    out["duration_is_live"] = json!(mode == Mode::Driving);
    if mode == Mode::Driving {
        out["duration_without_traffic_minutes"] = json!(minutes("staticDuration"));
    }
    out
}

fn straight_line_m(a: &Place, b: &Place) -> f64 {
    let (lat1, lat2) = (a.lat.to_radians(), b.lat.to_radians());
    let (dlat, dlng) = (lat2 - lat1, (b.lng - a.lng).to_radians());
    let h = (dlat / 2.0).sin().powi(2) + lat1.cos() * lat2.cos() * (dlng / 2.0).sin().powi(2);
    2.0 * 6_371_000.0 * h.sqrt().asin()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_json, body_partial_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(server: &MockServer) -> Client {
        Client::new("synthetic-key".into(), &server.uri(), &server.uri()).unwrap()
    }

    fn place(id: &str, lat: f64, lng: f64) -> Value {
        json!({"id": id, "displayName": {"text": format!("Example {id}")}, "formattedAddress": format!("{id} Example St"),
               "location": {"latitude": lat, "longitude": lng}, "types": ["point_of_interest"]})
    }

    async fn search_finds(server: &MockServer, query: &str, places: Value) {
        Mock::given(method("POST"))
            .and(path("/v1/places:searchText"))
            .and(header("X-Goog-Api-Key", "synthetic-key"))
            .and(body_partial_json(json!({"textQuery": query})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"places": places})))
            .mount(server)
            .await;
    }

    fn distance(to: &[&str], mode: Mode) -> Op {
        Op::Distance { from: "place A".into(), to: to.iter().map(|s| s.to_string()).collect(), mode }
    }

    #[tokio::test]
    async fn driving_reports_live_and_static_time_for_the_places_it_found() {
        let server = MockServer::start().await;
        search_finds(&server, "place A", json!([place("A", 40.0, -75.0)])).await;
        search_finds(&server, "place B", json!([place("B", 40.1, -75.0)])).await;
        search_finds(&server, "place C", json!([place("C", 40.2, -75.0)])).await;
        Mock::given(method("POST"))
            .and(path("/distanceMatrix/v2:computeRouteMatrix"))
            .and(header("X-Goog-Api-Key", "synthetic-key"))
            .and(body_json(json!({
                "origins": [{"waypoint": {"placeId": "A"}}],
                "destinations": [{"waypoint": {"placeId": "B"}}, {"waypoint": {"placeId": "C"}}],
                "travelMode": "DRIVE", "routingPreference": "TRAFFIC_AWARE"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"destinationIndex": 1, "status": {}, "condition": "ROUTE_NOT_FOUND"},
                {"status": {}, "condition": "ROUTE_EXISTS", "distanceMeters": 16093, "duration": "1510s", "staticDuration": "1200s"}])))
            .expect(1)
            .mount(&server)
            .await;
        let out = client(&server).answer(&distance(&["place B", "place C"], Mode::Driving)).await.unwrap();
        assert_eq!(out["from"]["address"], "A Example St");
        let first = &out["results"][0];
        assert_eq!(first["to"]["name"], "Example B");
        assert_eq!((&first["distance_km"], &first["distance_miles"]), (&json!(16.1), &json!(10.0)));
        assert_eq!((&first["duration_minutes"], &first["duration_without_traffic_minutes"]), (&json!(25.0), &json!(20.0)));
        assert_eq!(first["duration_is_live"], true);
        let second = &out["results"][1];
        assert!(second["error"].as_str().unwrap().contains("no route") && second["duration_minutes"].is_null(), "{second}");
    }

    #[tokio::test]
    async fn walking_and_transit_times_are_marked_static() {
        for (mode, api) in [(Mode::Walking, "WALK"), (Mode::Transit, "TRANSIT")] {
            let server = MockServer::start().await;
            search_finds(&server, "place A", json!([place("A", 40.0, -75.0)])).await;
            search_finds(&server, "place B", json!([place("B", 40.1, -75.0)])).await;
            Mock::given(path("/distanceMatrix/v2:computeRouteMatrix"))
                .and(body_json(json!({"origins": [{"waypoint": {"placeId": "A"}}],
                    "destinations": [{"waypoint": {"placeId": "B"}}], "travelMode": api})))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                    {"condition": "ROUTE_EXISTS", "distanceMeters": 800, "duration": "600s", "staticDuration": "600s"}])))
                .mount(&server)
                .await;
            let out = client(&server).answer(&distance(&["place B"], mode)).await.unwrap();
            assert_eq!(out["results"][0]["duration_is_live"], false, "{api}");
            assert!(out["results"][0]["duration_without_traffic_minutes"].is_null());
        }
    }

    #[tokio::test]
    async fn geocode_shows_the_match_and_what_else_it_could_be() {
        let server = MockServer::start().await;
        search_finds(&server, "springfield library", json!([place("1", 40.0, -75.0), place("2", 41.0, -75.0)])).await;
        let query = |q: &str| Op::Geocode { query: q.into() };
        let out = client(&server).answer(&query(" springfield library ")).await.unwrap();
        assert_eq!((&out["place_id"], &out["lat"], &out["types"][0]), (&json!("1"), &json!(40.0), &json!("point_of_interest")));
        assert_eq!(out["other_matches"][0]["place_id"], "2");
        search_finds(&server, "nowhere", json!([])).await;
        assert!(client(&server).answer(&query("nowhere")).await.unwrap_err().to_string().contains("no place found"));
        assert!(client(&server).answer(&query("  ")).await.is_err());
    }

    #[tokio::test]
    async fn nearby_keeps_open_places_inside_the_radius_nearest_first() {
        let server = MockServer::start().await;
        search_finds(&server, "place A", json!([place("A", 40.0, -75.0)])).await;
        let mut closed = place("closed", 40.001, -75.0);
        closed["businessStatus"] = json!("CLOSED_PERMANENTLY");
        let mut near = place("near", 40.002, -75.0);
        near["currentOpeningHours"] = json!({"openNow": true, "weekdayDescriptions": ["Monday: 8 AM – 5 PM"]});
        search_finds(&server, "cafe", json!([place("far", 40.5, -75.0), place("mid", 40.005, -75.0), near, closed])).await;
        let nearby = |radius| Op::Nearby { near: "place A".into(), kind: "cafe".into(), radius };
        let out = client(&server).answer(&nearby(1000.0)).await.unwrap();
        let ids: Vec<_> = out["places"].as_array().unwrap().iter().map(|p| p["place_id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["near", "mid"]);
        assert_eq!(out["places"][0]["straight_line_meters"], 222.0);
        assert_eq!((&out["places"][0]["open_now"], &out["places"][1]["open_now"]), (&json!(true), &Value::Null));
        for radius in [0.0, 50_001.0, f64::NAN] {
            assert!(client(&server).answer(&nearby(radius)).await.is_err(), "{radius}");
        }
    }

    #[tokio::test]
    async fn a_failed_lookup_says_so_once_and_reveals_no_key_or_place() {
        for (reply, expected) in [
            (ResponseTemplate::new(403).set_body_json(json!({"error": {"status": "PERMISSION_DENIED", "message": "synthetic-key"}})), "HTTP 403 (PERMISSION_DENIED)"),
            (ResponseTemplate::new(429).set_body_json(json!([{"error": {"status": "RESOURCE_EXHAUSTED"}}])), "HTTP 429 (RESOURCE_EXHAUSTED)"),
            (ResponseTemplate::new(500).set_body_string("oops"), "HTTP 500 (no reason given)"),
            (ResponseTemplate::new(200).set_body_string("<html>"), "not JSON"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST")).respond_with(reply).expect(1).mount(&server).await;
            let error = client(&server).answer(&distance(&["place B"], Mode::Driving)).await.unwrap_err();
            let text = format!("{error:#}");
            assert!(text.contains(expected) && text.contains("do not estimate"), "{text}");
            assert!(!text.contains("synthetic-key") && !text.contains("place A"), "{text}");
        }
        let down = Client::new("synthetic-key".into(), "http://127.0.0.1:1", "http://127.0.0.1:1").unwrap();
        let text = format!("{:#}", down.answer(&distance(&["place B"], Mode::Driving)).await.unwrap_err());
        assert!(text.contains("maps lookup failed") && !text.contains("127.0.0.1"), "{text}");
    }
}
