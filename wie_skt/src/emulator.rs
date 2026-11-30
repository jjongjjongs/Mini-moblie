use alloc::{
    borrow::ToOwned,
    boxed::Box,
    collections::BTreeMap,
    format, str,
    string::{String, ToString},
    vec,
    vec::Vec,
};

use jvm::{Result as JvmResult, runtime::JavaLangString};

use wie_backend::{DefaultTaskRunner, Emulator, Event, Platform, System, TitlePlatform, extract_zip, title_quirks};
use wie_core_arm::ArmCore;
use wie_jvm_support::{JvmSupport, RustJavaJvmImplementation};
use wie_util::{Result, WieError};

use crate::native;

pub struct SktEmulator {
    system: System,
    /// The CPU a native title runs on - see [`native`]. SK-VM titles run on the
    /// JVM alone and have none.
    core: Option<ArmCore>,
    lcd: native::LcdWatcher,
}

impl SktEmulator {
    pub fn from_archive(platform: Box<dyn Platform>, files: BTreeMap<String, Vec<u8>>) -> Result<Self> {
        // A native title has an executable and no descriptor; an SK-VM one
        // is the other way round.
        if !files.iter().any(|x| x.0.ends_with(".msd")) && native::loadable_archive(&files) {
            let loaded = native::load(platform, files)?;

            return Ok(Self {
                system: loaded.system,
                core: Some(loaded.core),
                lcd: native::LcdWatcher::default(),
            });
        }

        let msd_file = files.iter().find(|x| x.0.ends_with(".msd")).unwrap();
        let msd = SktMsd::parse(msd_file.0, msd_file.1);

        tracing::info!("Loading app {}, mclass {}", msd.id, msd.main_class);

        let jar_filename = msd_file.0.replace(".msd", ".jar");

        // An empty main class is a descriptor that did not carry one. Passing
        // it through as `Some("")` would reach `resolve_class("")`; `None` is
        // what `do_start` reports as a missing main class.
        let main_class = if msd.main_class.is_empty() { None } else { Some(msd.main_class) };

        Self::load(platform, &jar_filename, &msd.id, main_class, msd.properties, &files)
    }

    pub fn from_jar(platform: Box<dyn Platform>, jar_filename: &str, jar: Vec<u8>, id: &str, main_class_name: Option<String>) -> Result<Self> {
        let files = [(jar_filename.to_owned(), jar)].into_iter().collect();

        Self::load(platform, jar_filename, id, main_class_name, BTreeMap::new(), &files)
    }

    pub fn loadable_archive(files: &BTreeMap<String, Vec<u8>>) -> bool {
        files.iter().any(|x| x.0.ends_with(".msd")) || native::loadable_archive(files)
    }

    pub fn loadable_jar(jar: &[u8]) -> bool {
        jar.starts_with(b"\x20\x00\x00\x00\x00\x00\x00\x00")
    }

    /// The panel this archive's title was drawn for, when that is not the one
    /// a host would pick by default.
    ///
    /// A host has to size its screen before there is an emulator to ask, so
    /// this reads the archive's own `.msd` and answers from the quirk table.
    /// `None` means the title has nothing to say and the host's own default
    /// stands, which is every SK-VM title until one is shown to need
    /// otherwise.
    pub fn screen_size(archive: &[u8]) -> Option<(u32, u32)> {
        let files = extract_zip(archive).ok()?;
        let (filename, data) = files.iter().find(|x| x.0.ends_with(".msd"))?;
        let msd = SktMsd::parse(filename, data);

        title_quirks(TitlePlatform::Skt, &msd.id)
            .screen_size
            .or_else(|| skvm_panel(&msd.properties))
    }

    fn load(
        platform: Box<dyn Platform>,
        jar_filename: &str,
        id: &str,
        main_class_name: Option<String>,
        properties: BTreeMap<String, String>,
        files: &BTreeMap<String, Vec<u8>>,
    ) -> Result<Self> {
        let system = System::new(platform, id, id, DefaultTaskRunner);
        system.set_title_clip_includes_far_edge(title_quirks(TitlePlatform::Skt, id).clip_includes_far_edge);
        system.set_title_clears_screen_each_paint(title_quirks(TitlePlatform::Skt, id).clears_screen_each_paint);
        system.set_title_keys_as_skvm_scancodes(title_quirks(TitlePlatform::Skt, id).keys_as_skvm_scancodes);
        if title_quirks(TitlePlatform::Skt, id).owns_graphics_state {
            system.set_title_owns_graphics_state();
        }

        // An SK-VM Canvas reports sixteen rows fewer than the display - the
        // rows the handset kept for its soft-key bar - and titles add them back:
        // 이터널사가 takes its screen height as `getHeight() + 16`. Answering the
        // display put everything such a title anchors to the bottom sixteen rows
        // too low, off the end of the screen; the reference emulator (wfeature,
        // `canvasReservedRows`) counts fifty-one titles that do it. Only the
        // number changes: the drawing surface is still the whole display.
        system.set_displayable_reserved_rows(16);

        // SK-VM titles ask for archive entries in a case the archive does not
        // use - they ship `Data/Map01.dat` and open `data/map01.dat`. The
        // reference emulator resolves those case-insensitively
        // (`aram-core/loader/skvm.findCaseInsensitive`); without it the read
        // simply misses and the title stops at a resource it can see.
        system.filesystem().enable_case_insensitive_reads();

        for (filename, data) in files {
            system.filesystem().add_virtual(filename, data.clone())
        }

        let mut system_clone = system.clone();
        let jar_filename_clone = jar_filename.to_owned();

        system.spawn(async move || Self::do_start(&mut system_clone, jar_filename_clone, properties, main_class_name).await);

        Ok(Self {
            system,
            core: None,
            lcd: native::LcdWatcher::default(),
        })
    }

    #[tracing::instrument(name = "start", skip_all)]
    async fn do_start(
        system: &mut System,
        jar_filename: String,
        properties: BTreeMap<String, String>,
        main_class_name: Option<String>,
    ) -> Result<()> {
        let system_properties = [
            ("MIN", "01000000000"),
            ("m.MIN", "01000000000"),
            ("m.COLOR", "7"),
            ("m.VENDER", "vender"),
            ("m.CARRIER", "SKT"),
            ("m.SK_VM", "10"),
            // Handset facts titles read straight into `String.equals` with no
            // null check: 드래곤아이즈 compares m.EXT_SW against "600" in its
            // MIDlet constructor, and died there on the null a missing
            // property answers. The values match none of the constants a
            // title compares against (wfeature answers the same).
            ("m.MODEL", "0"),
            ("m.MONDEL", "0"),
            ("m.EXT_SW", "0"),
            ("m.TYPE", "0"),
            ("com.xce.wipi.version", ""),
        ];
        let properties = properties
            .into_iter()
            .map(|(k, v)| (format!("wie.appProperty.{k}"), v))
            .collect::<Vec<_>>();
        let properties = system_properties
            .into_iter()
            .chain(properties.iter().map(|(k, v)| (k.as_ref(), v.as_ref())))
            .collect::<Vec<_>>();

        let protos = [
            wie_midp::get_protos().into(),
            wie_skvm::get_protos().into(),
            wie_wipi_java::get_protos().into(),
        ];
        let jvm = JvmSupport::new_jvm(system, Some(&jar_filename), Box::new(protos), &properties, RustJavaJvmImplementation).await?;

        let main_class_name = if let Some(x) = main_class_name {
            x.replace('.', "/")
        } else {
            return Err(WieError::FatalError("Main class not found".into()))?;
        };

        let main_class = jvm.resolve_class(&main_class_name).await.unwrap();
        let main_class_java = JavaLangString::from_rust_string(&jvm, &main_class_name).await.unwrap();

        let result: JvmResult<()> = if jvm.is_inherited_from(&*main_class.definition, "javax/microedition/midlet/MIDlet") {
            jvm.invoke_static("net/wie/Launcher", "start", "(Ljava/lang/String;)V", (main_class_java,))
                .await
        } else {
            let mut args = jvm.instantiate_array("Ljava/lang/String;", 1).await.unwrap();
            jvm.store_array(&mut args, 0, vec![main_class_java]).await.unwrap();
            jvm.invoke_static("org/kwis/msp/lcdui/Main", "main", "([Ljava/lang/String;)V", (args,))
                .await
        };

        if let Err(x) = result {
            return Err(JvmSupport::to_wie_err(&jvm, x).await);
        }

        Ok(())
    }
}

impl Emulator for SktEmulator {
    fn handle_event(&mut self, event: Event) {
        self.system.event_queue().push(event)
    }

    /// Whether nothing is runnable until a timer fires. See
    /// [`wie_backend::Emulator::is_idle`].
    ///
    /// Without this the emulator inherits the trait's conservative "never
    /// idle", and a host that runs `tick` to a time budget spins the whole
    /// budget out however little the title is doing - so every title on this
    /// platform held a CPU at its top clock for as long as it ran. LGT titles
    /// answered this from the start and stayed cool; KTF ones did not, which is
    /// what a Y700 measured as 3.2GHz on every KTF game and 0.8GHz on the rest.
    fn is_idle(&self) -> bool {
        self.system.is_idle()
    }

    fn sleep_hint(&self) -> Option<u64> {
        self.system.idle_for()
    }

    fn tick(&mut self) -> Result<()> {
        self.system.tick().map_err(|x| match &self.core {
            // Where a native title was when it stopped is the first thing
            // anyone needs to read the error.
            Some(core) => {
                let registers = core.dump_reg_stack(0x10_0000);
                match x {
                    WieError::FatalError(message) => WieError::FatalError(format!("{message}\n{registers}")),
                    _ => WieError::FatalError(format!("{x}\n{registers}")),
                }
            }
            None => x,
        })?;

        if let Some(core) = &self.core {
            self.lcd.tick(core, &self.system);
        }

        Ok(())
    }
}

struct SktMsd {
    id: String,
    main_class: String,
    properties: BTreeMap<String, String>,
}

impl SktMsd {
    /// Parses a `.msd` descriptor.
    ///
    /// The format is one `key: value` per line, but the values are not written
    /// to a fixed shape - `MIDlet-1` may or may not have a space after the
    /// colon, lines may end with CRLF, and a truncated descriptor may not
    /// carry the main class at all. The reference loader answers that with a
    /// descriptor parser that reports a format error
    /// (`aram-core/loader/skvm.ParseDescriptor`); here every field is optional
    /// and a missing main class is caught later, where it can be reported,
    /// rather than by indexing off the end of a line.
    ///
    /// The text is EUC-KR, as the handset wrote it, unless it happens to read
    /// as UTF-8. Reading it as UTF-8 alone dropped every line that carried
    /// Korean - 디지몬RPGII names itself in `MIDlet-1`, so the line holding its
    /// main class was the one thrown away and the title stopped at `Main
    /// class not found`.
    pub fn parse(filename: &str, data: &[u8]) -> Self {
        let mut main_class = String::new();
        let mut id: String = filename.split('.').next().unwrap_or(filename).into();
        let mut properties = BTreeMap::new();

        let text = match str::from_utf8(data) {
            Ok(text) => text.into(),
            Err(_) => encoding_rs::EUC_KR.decode(data).0,
        };

        for line in text.split('\n') {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let (key, value) = (key.trim(), value.trim());

            match key {
                // `MIDlet-1: <name>, <icon>, <class>`. The icon is routinely
                // empty and the name routinely holds no comma, but neither is
                // guaranteed, so the class is taken as the third field and
                // nothing is assumed about the ones before it.
                "MIDlet-1" => {
                    if let Some(class) = value.split(',').nth(2) {
                        main_class = class.trim().to_string();
                    }
                }
                "DD-ProgName" => id = value.to_string(),
                _ => {}
            }

            tracing::info!("Adding property {}={}", key, value);
            properties.insert(key.to_string(), value.to_string());
        }

        Self { id, main_class, properties }
    }
}

/// SK-VM titles drawn for a smaller picture than the panel, by the content
/// number their store gave them - the `jid` of `MIDlet-X-Update-URL`. Their
/// descriptors carry no `DD-ProgName`, and the file is named after its slot on
/// the handset (`4.msd`), so that number is the one thing that says which
/// title this is.
const SKVM_PANELS: &[(&str, (u32, u32))] = &[
    // 러브헌터 에로스 (팔라딘): centres a 176x178 picture on whatever panel it
    // is given - on 240x320 a small square in a wide black frame, on 176x220
    // a band between black strips.
    ("20303", (176, 178)),
];

fn skvm_panel(properties: &BTreeMap<String, String>) -> Option<(u32, u32)> {
    let url = properties.get("MIDlet-X-Update-URL")?;
    let jid = url.split(['?', '&']).find_map(|x| x.strip_prefix("jid="))?;

    SKVM_PANELS.iter().find(|(id, _)| *id == jid).map(|(_, panel)| *panel)
}

#[cfg(test)]
mod tests {
    use super::{SktMsd, skvm_panel};

    #[test]
    fn an_skvm_title_is_known_by_its_store_content_number() {
        let msd = SktMsd::parse(
            "[SKVM6] Love Hunter eros/4.msd",
            b"MIDlet-1:LoveHunter,,eros.LoveHunter\r\nMIDlet-X-Update-URL: http://cds.nate.com:12000/SkvmMsd/SkvmMsdPro.dll?cid=35162&jid=20303\r\n",
        );

        assert_eq!(skvm_panel(&msd.properties), Some((176, 178)));
        assert_eq!(skvm_panel(&SktMsd::parse("4.msd", b"MIDlet-1:A,,a.A\n").properties), None);
    }

    #[test]
    fn a_descriptor_gives_up_its_id_and_main_class() {
        let msd = SktMsd::parse("app.msd", b"MIDlet-1: Game, , com.example.Main\nDD-ProgName: SK0123\n");

        assert_eq!(msd.id, "SK0123");
        assert_eq!(msd.main_class, "com.example.Main");
        assert_eq!(msd.properties.get("MIDlet-1").map(|x| x.as_str()), Some("Game, , com.example.Main"));
    }

    /// Descriptors come with CRLF line endings and without the space after the
    /// colon just as often as with it.
    #[test]
    fn crlf_and_a_missing_space_after_the_colon_read_the_same() {
        let msd = SktMsd::parse("app.msd", b"MIDlet-1:Game,,com.example.Main\r\nDD-ProgName:SK0123\r\n");

        assert_eq!(msd.id, "SK0123");
        assert_eq!(msd.main_class, "com.example.Main");
    }

    /// Without `DD-ProgName` the descriptor filename is the id, and a filename
    /// with no extension is still a usable one.
    #[test]
    fn the_filename_stands_in_for_a_missing_prog_name() {
        assert_eq!(SktMsd::parse("SK9999.msd", b"MIDlet-1: G, , C\n").id, "SK9999");
        assert_eq!(SktMsd::parse("SK9999", b"").id, "SK9999");
    }

    /// A truncated `MIDlet-1` used to be read by slicing past its end. It now
    /// leaves the main class empty, which `do_start` reports.
    #[test]
    fn a_truncated_midlet_line_leaves_the_main_class_empty() {
        let msd = SktMsd::parse("app.msd", b"MIDlet-1: Game\nMIDlet-2\n");

        assert!(msd.main_class.is_empty());
    }

    /// A descriptor in EUC-KR - the handset's own encoding - gives up the
    /// fields on its Korean lines too, main class included.
    #[test]
    fn an_euc_kr_descriptor_keeps_its_korean_lines() {
        let (name, _, _) = encoding_rs::EUC_KR.encode("MIDlet-Name: 디지몬RPGII\r\nMIDlet-1: 디지몬RPGII,,exceptGame.Digi2Midlet\r\n");
        let msd = SktMsd::parse("0052634065.msd", &name);

        assert_eq!(msd.main_class, "exceptGame.Digi2Midlet");
        assert_eq!(msd.properties.get("MIDlet-Name").map(|x| x.as_str()), Some("디지몬RPGII"));
    }

    /// A line with no colon is not a property, and a descriptor made of them
    /// parses to nothing rather than panicking.
    #[test]
    fn lines_without_a_separator_are_skipped() {
        let msd = SktMsd::parse("app.msd", b"garbage\n\nmore garbage\n");

        assert!(msd.properties.is_empty());
        assert!(msd.main_class.is_empty());
    }
}
