use std::{
    borrow::Cow,
    collections::HashMap,
    fmt,
    path::Path,
    sync::{Arc, Mutex, PoisonError, atomic::AtomicBool},
    time::Duration,
};

use crate::{
    api::{self, ForwardCollection, Languages, ReverseCollection},
    error::{Error, Result},
    http::{
        bounds,
        problem::Problem,
        server::{
            self, AUTOCOMPLETE, GEOCODE, GeocodeRequest, Named, PLACES, PlacesRequest, REVERSE,
        },
    },
    ids::Catalogue,
    pack::Reader,
    record::Layer,
    resources::Resources,
    reverse::{GeocodeOptions, PackReverseGeocoder},
    search::{Caller, TextSearchOptions, TextSearcher},
    stop::{self, Stop},
};

const CALLER_CACHE_ENTRIES: usize = 4_096;

#[derive(Default)]
pub(crate) struct CallerCache(Mutex<HashMap<(u64, u64), Arc<Caller>>>);

impl CallerCache {
    pub(crate) fn at(&self, geocoder: &Geocoder, lon: f64, lat: f64) -> Result<Arc<Caller>> {
        let key = (lon.to_bits(), lat.to_bits());
        if let Some(caller) = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
        {
            return Ok(Arc::clone(caller));
        }
        let caller = Arc::new(server::caller_at(geocoder, lon, lat)?);
        let mut cache = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if cache.len() >= CALLER_CACHE_ENTRIES {
            cache.clear();
        }
        cache.insert(key, Arc::clone(&caller));
        Ok(caller)
    }
}

pub struct Geocoder {
    pub(crate) pack: Arc<Reader>,
    pub(crate) searcher: TextSearcher,
    pub(crate) places: TextSearcher,
    pub(crate) catalogue: Option<Arc<Catalogue>>,
    pub(crate) reverse_geocoder: PackReverseGeocoder,
    pub(crate) callers: CallerCache,
}

impl fmt::Debug for Geocoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Geocoder").finish_non_exhaustive()
    }
}

impl Geocoder {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(path.as_ref(), &Resources::probe())
    }

    pub(crate) fn open_with(path: &Path, resources: &Resources) -> Result<Self> {
        let pack = Arc::new(Reader::open(path)?);
        pack.container()
            .advise_random_reads(resources.available_memory_bytes);
        crate::categories::load();
        crate::parse::lattice::postcode::Table::global();
        let searcher = TextSearcher::from_pack(Arc::clone(&pack))?;
        Ok(Self {
            places: searcher.places(),
            searcher,
            reverse_geocoder: PackReverseGeocoder::from_pack(Arc::clone(&pack))?,
            catalogue: Catalogue::open(pack.container())?,
            pack,
            callers: CallerCache::default(),
        })
    }

    pub fn within<T>(
        &self,
        timeout: Duration,
        lookup: impl FnOnce(&Self) -> Result<T>,
    ) -> Result<T> {
        let stop = Stop::new(timeout, Arc::new(AtomicBool::new(false)));
        stop::within(stop, || lookup(self))
    }

    pub fn autocomplete(&self, options: TextSearchOptions) -> Result<ForwardCollection> {
        let query = bounds::validate_query_length(&options.query).map_err(rejected)?;
        bounds::validate_autocomplete_limit(options.limit).map_err(rejected)?;
        let options = within_bounds(TextSearchOptions { query, ..options })?;
        let layer = options
            .layer
            .as_deref()
            .map(|layer| {
                Layer::parse(layer).ok_or_else(|| Error::BadOptions("unknown layer".into()))
            })
            .transpose()?;
        let mut collection = (AUTOCOMPLETE.answer)(self, in_local_names((options, layer)))?;
        api::place_labels(&mut collection);
        Ok(collection)
    }

    pub fn places(&self, options: TextSearchOptions) -> Result<ForwardCollection> {
        let request = PlacesRequest::Text(searchable(options)?);
        (PLACES.answer)(self, in_local_names(request))
    }

    pub fn places_by_id(&self, ids: &[String]) -> Result<ForwardCollection> {
        let catalogue = self.catalogue.clone().ok_or(Error::MissingSection {
            section: "id catalogue",
        })?;
        let ids = server::place_ids(&ids.join(","), ids.len()).map_err(rejected)?;
        (PLACES.answer)(self, in_local_names(PlacesRequest::Ids { catalogue, ids }))
    }

    pub fn geocode(&self, options: TextSearchOptions) -> Result<ForwardCollection> {
        let request = GeocodeRequest::Text(searchable(options)?);
        (GEOCODE.answer)(self, in_local_names(request))
    }

    pub fn reverse(&self, options: GeocodeOptions, limit: usize) -> Result<ReverseCollection> {
        let request = server::reverse_bounded(options, None, limit).map_err(rejected)?;
        (REVERSE.answer)(self, in_local_names(request))
    }
}

fn in_local_names<R>(request: R) -> Named<R> {
    Named {
        request,
        languages: Languages::default(),
    }
}

fn searchable(options: TextSearchOptions) -> Result<TextSearchOptions> {
    let query = bounds::validate_query(&options.query).map_err(rejected)?;
    bounds::validate_search_limit(options.limit).map_err(rejected)?;
    within_bounds(TextSearchOptions { query, ..options })
}

fn within_bounds(options: TextSearchOptions) -> Result<TextSearchOptions> {
    let corners = options
        .bbox
        .map(|bbox| [[bbox.min_lon, bbox.min_lat], [bbox.max_lon, bbox.max_lat]]);
    for [lon, lat] in options
        .focus
        .into_iter()
        .chain(corners.into_iter().flatten())
    {
        bounds::validate_coords(lon, lat).map_err(rejected)?;
    }
    Ok(options)
}

#[expect(clippy::needless_pass_by_value, reason = "passed to map_err")]
fn rejected(problem: Problem) -> Error {
    Error::BadOptions(Cow::Owned(
        problem.detail().unwrap_or("invalid request").to_string(),
    ))
}
