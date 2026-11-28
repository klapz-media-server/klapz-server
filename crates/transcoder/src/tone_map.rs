//! HDR to SDR: when an encode tone-maps its picture, and the filters that do it.
//!
//! The bundled ffmpeg's `tonemap` is Plex's: it reads P010 in PQ itself and writes BT.709 NV12,
//! with no linear-light step before it, and refuses float input and any transfer but PQ.
//! Upstream's takes linear float only, so another ffmpeg tone-maps nothing here. HLG
//! is brought to PQ first by `zscale`, which only builds with zimg carry: without it, HLG has
//! no software path and goes as it is. The filters run in software after scaling; a hardware
//! path (`tonemap_cuda`, `tonemap_opencl`) belongs beside [`ToneMap::filters`] once the
//! transcoder decodes on a GPU.

use tokio::process::Command;

/// How a source's picture spans brightness.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DynamicRange {
    #[default]
    Sdr,
    Pq,
    Hlg,
    /// Dolby Vision with no base layer another decoder reads: profile 5.
    DolbyVisionOnly,
}

/// The curve brightness above SDR's is drawn onto SDR's with, as `tonemap` names it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Curve {
    /// ITU-R BT.2390. This build's software one clips at 100 cd/m².
    Bt2390,
    #[default]
    Hable,
    Mobius,
    Reinhard,
    Clip,
}

impl Curve {
    pub const ALL: [Self; 5] = [
        Self::Bt2390,
        Self::Hable,
        Self::Mobius,
        Self::Reinhard,
        Self::Clip,
    ];

    /// The name `tonemap` knows it by, which is what reaches the process.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Bt2390 => "bt2390",
            Self::Hable => "hable",
            Self::Mobius => "mobius",
            Self::Reinhard => "reinhard",
            Self::Clip => "clip",
        }
    }

    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|curve| curve.name() == name)
    }
}

/// The color range tone-mapped video is written in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OutputRange {
    /// The source's: `tonemap` keeps it.
    #[default]
    Auto,
    Limited,
    Full,
}

impl OutputRange {
    pub const ALL: [Self; 3] = [Self::Auto, Self::Limited, Self::Full];

    /// The name the settings know it by, ffmpeg's.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Limited => "tv",
            Self::Full => "pc",
        }
    }

    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|range| range.name() == name)
    }
}

/// How an owner tunes tone mapping. Numbers reach the command line as Rust writes an `f64`,
/// digits and a point: never a caller's text.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ToneMapping {
    pub curve: Curve,
    pub range: OutputRange,
    /// `tonemap`'s `desat`: 0 off.
    pub desaturation: f64,
    /// `tonemap`'s `peak`, in multiples of the 100 cd/m² reference white; 0 reads it from the
    /// frame's metadata.
    pub peak: f64,
    /// `tonemap`'s `param`; `None` leaves the curve its own.
    pub parameter: Option<f64>,
}

impl Default for ToneMapping {
    fn default() -> Self {
        Self {
            curve: Curve::default(),
            range: OutputRange::default(),
            desaturation: 0.0,
            peak: 0.0,
            parameter: None,
        }
    }
}

/// The filters this transcoder's ffmpeg was built with that tone mapping depends on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToneMapFilters {
    /// Plex's `tonemap`, which reads P010 in PQ: the one the chain is written for.
    pub plex_tonemap: bool,
    pub zscale: bool,
}

impl ToneMapFilters {
    /// From `ffmpeg -filters`, a line per filter, its flags then its name; and from
    /// `ffmpeg -h filter=tonemap`, whose curves tell Plex's apart: it alone offers `bt2390`.
    #[must_use]
    pub fn read(listing: &str, tonemap_help: &str) -> Self {
        let listed = |name: &str| {
            listing
                .lines()
                .any(|line| line.split_whitespace().nth(1) == Some(name))
        };
        let plex_tonemap = tonemap_help
            .lines()
            .any(|line| line.split_whitespace().next() == Some("bt2390"));
        Self {
            plex_tonemap: listed("tonemap") && plex_tonemap,
            zscale: listed("zscale"),
        }
    }

    /// What `binary` has. One that cannot be run has nothing: its streams fail on their own,
    /// and tone mapping is no reason to refuse them sooner.
    pub(crate) async fn of(binary: &std::path::Path) -> Self {
        let output = |args: &'static [&'static str]| async move {
            match Command::new(binary)
                .args(args)
                .kill_on_drop(true)
                .output()
                .await
            {
                Ok(output) => String::from_utf8_lossy(&output.stdout).into_owned(),
                Err(error) => {
                    tracing::warn!(%error, "could not list the transcoder's filters");
                    String::new()
                }
            }
        };
        Self::read(
            &output(&["-hide_banner", "-filters"]).await,
            &output(&["-hide_banner", "-h", "filter=tonemap"]).await,
        )
    }
}

/// A tone mapping an encode applies.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ToneMap {
    pub mapping: ToneMapping,
    /// Brought to PQ by `zscale` before `tonemap`.
    from_hlg: bool,
}

/// What happens to a source's dynamic range on its way to a player.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ToneMapDecision {
    AsIs,
    ToSdr(ToneMap),
    /// The player needs SDR and this source cannot be brought to it here: it goes as it is,
    /// colors wrong, which whoever starts it is to be told.
    Unsupported,
}

/// Whether an encode tone-maps. `mapping` is `None` when an owner turned tone mapping off, and
/// HDR then goes as it is, as it did before tone mapping existed.
#[must_use]
pub fn decide(
    source: DynamicRange,
    player_hdr: bool,
    mapping: Option<ToneMapping>,
    filters: ToneMapFilters,
) -> ToneMapDecision {
    let Some(mapping) = mapping else {
        return ToneMapDecision::AsIs;
    };
    if player_hdr || source == DynamicRange::Sdr {
        return ToneMapDecision::AsIs;
    }
    if !filters.plex_tonemap {
        return ToneMapDecision::Unsupported;
    }
    match source {
        DynamicRange::Sdr => ToneMapDecision::AsIs,
        DynamicRange::Pq => ToneMapDecision::ToSdr(ToneMap {
            mapping,
            from_hlg: false,
        }),
        DynamicRange::Hlg if filters.zscale => ToneMapDecision::ToSdr(ToneMap {
            mapping,
            from_hlg: true,
        }),
        DynamicRange::Hlg | DynamicRange::DolbyVisionOnly => ToneMapDecision::Unsupported,
    }
}

impl ToneMap {
    /// The filters between scaling and the encoder's pixel format, each followed by a comma.
    pub(crate) fn filters(&self) -> String {
        let mapping = &self.mapping;
        let mut options = vec![
            format!("tonemap={}", mapping.curve.name()),
            format!("desat={}", mapping.desaturation),
        ];
        // A peak below the signal turns bt2390's highlights black (a division by zero in the
        // patched filter), and changes nothing else of its curve.
        if mapping.peak > 0.0 && mapping.curve != Curve::Bt2390 {
            options.push(format!("peak={}", mapping.peak));
        }
        if let Some(parameter) = mapping.parameter {
            options.push(format!("param={parameter}"));
        }
        let mut chain = String::new();
        if self.from_hlg {
            // HLG's reference display is 1,000 cd/m² (BT.2100), which its scene light is
            // shown at before being written as PQ.
            chain.push_str("zscale=transfer=smpte2084:primaries=bt2020:matrix=bt2020nc:npl=1000,");
        }
        chain.push_str("format=p010le,tonemap=");
        chain.push_str(&options.join(":"));
        chain.push(',');
        if mapping.range != OutputRange::Auto {
            // Without the matrices, the scaler takes the frame for the source's BT.2020.
            chain.push_str("scale=in_color_matrix=bt709:out_color_matrix=bt709:out_range=");
            chain.push_str(mapping.range.name());
            chain.push(',');
        }
        chain
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLEX_TONEMAP: ToneMapFilters = ToneMapFilters {
        plex_tonemap: true,
        zscale: false,
    };
    const ALL_FILTERS: ToneMapFilters = ToneMapFilters {
        plex_tonemap: true,
        zscale: true,
    };

    #[test]
    fn hdr_is_tone_mapped_only_for_a_player_that_displays_sdr() {
        let on = Some(ToneMapping::default());
        for filters in [PLEX_TONEMAP, ALL_FILTERS] {
            assert!(matches!(
                decide(DynamicRange::Pq, false, on, filters),
                ToneMapDecision::ToSdr(_)
            ));
            for source in [
                DynamicRange::Sdr,
                DynamicRange::Pq,
                DynamicRange::Hlg,
                DynamicRange::DolbyVisionOnly,
            ] {
                assert_eq!(decide(source, true, on, filters), ToneMapDecision::AsIs);
                assert_eq!(decide(source, false, None, filters), ToneMapDecision::AsIs);
            }
            assert_eq!(
                decide(DynamicRange::Sdr, false, on, filters),
                ToneMapDecision::AsIs
            );
            assert_eq!(
                decide(DynamicRange::DolbyVisionOnly, false, on, filters),
                ToneMapDecision::Unsupported
            );
        }
    }

    #[test]
    fn nothing_is_tone_mapped_without_plexs_tonemap() {
        let on = Some(ToneMapping::default());
        let stock = ToneMapFilters {
            plex_tonemap: false,
            zscale: true,
        };
        for source in [DynamicRange::Pq, DynamicRange::Hlg] {
            assert_eq!(
                decide(source, false, on, stock),
                ToneMapDecision::Unsupported
            );
            assert_eq!(decide(source, true, on, stock), ToneMapDecision::AsIs);
            assert_eq!(decide(source, false, None, stock), ToneMapDecision::AsIs);
        }
        assert_eq!(
            decide(DynamicRange::Sdr, false, on, stock),
            ToneMapDecision::AsIs
        );
    }

    #[test]
    fn hlg_needs_zscale() {
        let on = Some(ToneMapping::default());
        assert_eq!(
            decide(DynamicRange::Hlg, false, on, PLEX_TONEMAP),
            ToneMapDecision::Unsupported
        );
        let ToneMapDecision::ToSdr(map) = decide(DynamicRange::Hlg, false, on, ALL_FILTERS) else {
            panic!("HLG is tone-mapped once zscale is there");
        };
        assert_eq!(
            map.filters(),
            "zscale=transfer=smpte2084:primaries=bt2020:matrix=bt2020nc:npl=1000,\
             format=p010le,tonemap=tonemap=hable:desat=0,"
        );
    }

    #[test]
    fn pq_goes_straight_to_tonemap_with_the_options_set() {
        let tone_map = |mapping| ToneMap {
            mapping,
            from_hlg: false,
        };
        assert_eq!(
            tone_map(ToneMapping::default()).filters(),
            "format=p010le,tonemap=tonemap=hable:desat=0,"
        );
        assert_eq!(
            tone_map(ToneMapping {
                curve: Curve::Bt2390,
                peak: 10.0,
                ..ToneMapping::default()
            })
            .filters(),
            "format=p010le,tonemap=tonemap=bt2390:desat=0,"
        );
        assert_eq!(
            tone_map(ToneMapping {
                curve: Curve::Mobius,
                range: OutputRange::Full,
                desaturation: 0.5,
                peak: 10.0,
                parameter: Some(0.3),
            })
            .filters(),
            "format=p010le,tonemap=tonemap=mobius:desat=0.5:peak=10:param=0.3,\
             scale=in_color_matrix=bt709:out_color_matrix=bt709:out_range=pc,"
        );
    }

    /// `-h filter=tonemap` of ffmpeg-plex 9.1, and of a stock ffmpeg 8 (gyan.dev, 2025-08-20).
    const PLEX_TONEMAP_HELP: &str = r"Filter tonemap
  Conversion to/from different dynamic ranges.
    slice threading supported
    Inputs:
       #0: default (video)
    Outputs:
       #0: default (video)
tonemap AVOptions:
   tonemap           <int>        ..FV....... tonemap algorithm selection (from 0 to 7) (default bt2390)
     none            0            ..FV.......
     linear          1            ..FV.......
     gamma           2            ..FV.......
     clip            3            ..FV.......
     reinhard        4            ..FV.......
     hable           5            ..FV.......
     mobius          6            ..FV.......
     bt2390          7            ..FV.......
   param             <double>     ..FV....... tonemap parameter (from DBL_MIN to DBL_MAX) (default nan)
   desat             <double>     ..FV....... desaturation strength (from 0 to DBL_MAX) (default 2)
   peak              <double>     ..FV....... signal peak override (from 0 to DBL_MAX) (default 0)";
    const STOCK_TONEMAP_HELP: &str = r"Filter tonemap
  Conversion to/from different dynamic ranges.
    slice threading supported
    Inputs:
       #0: default (video)
    Outputs:
       #0: default (video)
tonemap AVOptions:
   tonemap           <int>        ..FV....... tonemap algorithm selection (from 0 to 6) (default none)
     none            0            ..FV.......
     linear          1            ..FV.......
     gamma           2            ..FV.......
     clip            3            ..FV.......
     reinhard        4            ..FV.......
     hable           5            ..FV.......
     mobius          6            ..FV.......
   param             <double>     ..FV....... tonemap parameter (from DBL_MIN to DBL_MAX) (default nan)
   desat             <double>     ..FV....... desaturation strength (from 0 to DBL_MAX) (default 2)
   peak              <double>     ..FV....... signal peak override (from 0 to DBL_MAX) (default 0)";
    const LISTING: &str =
        " .S tonemap           V->V       Conversion to/from different dynamic ranges.
 .. tonemap_opencl    V->V       Perform HDR to SDR conversion with tonemapping.
";

    #[test]
    fn plexs_tonemap_is_told_apart_by_its_bt2390_curve() {
        assert_eq!(
            ToneMapFilters::read(LISTING, PLEX_TONEMAP_HELP),
            PLEX_TONEMAP
        );
        let with_zscale = format!("{LISTING} .S zscale            V->V       Apply resizing.\n");
        assert_eq!(
            ToneMapFilters::read(&with_zscale, STOCK_TONEMAP_HELP),
            ToneMapFilters {
                plex_tonemap: false,
                zscale: true,
            }
        );
        assert_eq!(
            ToneMapFilters::read(&with_zscale, PLEX_TONEMAP_HELP),
            ALL_FILTERS
        );
        // A binary that could not be run, or one without the filter, answers nothing useful.
        assert_eq!(ToneMapFilters::read("", ""), ToneMapFilters::default());
        assert_eq!(
            ToneMapFilters::read("", PLEX_TONEMAP_HELP),
            ToneMapFilters::default()
        );
    }

    #[test]
    fn names_round_trip() {
        for curve in Curve::ALL {
            assert_eq!(Curve::named(curve.name()), Some(curve));
        }
        for range in OutputRange::ALL {
            assert_eq!(OutputRange::named(range.name()), Some(range));
        }
    }
}
