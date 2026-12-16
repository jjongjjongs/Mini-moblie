use alloc::vec;

use java_class_proto::{JavaFieldProto, JavaMethodProto};
use java_constants::MethodAccessFlags;
use java_runtime::classes::java::lang::Runnable;
use jvm::{ClassInstanceRef, JavaError, Jvm, Result as JvmResult, runtime::JavaLangString};

use wie_jvm_support::{WieJavaClassProto, WieJvmContext};

use crate::classes::javax::microedition::{
    lcdui::{Displayable, Graphics, Image},
    midlet::MIDlet,
};

// class javax.microedition.lcdui.Display
pub struct Display;

/// How long a host paint stands down after the guest paints a frame of its own.
///
/// A title can drive its own frame loop - `repaint` to ask, `serviceRepaints` to
/// enter `paint` - and a frame loop that lives inside `paint` advances the world
/// once per entry. A host paint arriving beside it is therefore not a wasted draw
/// but a second step the title did not take: the reference has a scrolling title
/// whose world moved three times per step, laying the same column of terrain down
/// at three offsets, and everything that looked like the cause - the blit argument
/// order, the overlapping snapshot, the palette transparency, the tile decode, the
/// anchor - turned out to be correct.
///
/// 200ms is measured against this corpus. Bigi 미궁 drives its own screen at a very
/// steady 12.5 frames a second, and 81ms is the worst gap between two of its
/// paints, so this is about two and a half times the longest wait a driving title
/// asks for.
///
/// **Guest time rather than a count of host paints**, which is what the reference
/// bounds it by, because a count means something different on every frontend: the
/// probe's host paint arrives every 40 ticks and a display's every 16, so eight of
/// them is a fifth of a second in one place and two and a half seconds in the
/// other. A duration reads the same everywhere.
///
/// **The expiry is the half that matters.** Standing down for good on the first
/// `serviceRepaints` looks simpler and is wrong: one local archive paints twice,
/// 22ms apart, and then draws the whole rest of its run from a host paint it never
/// asks for. Counting the calls does not separate the two shapes either - a load
/// screen and a frame loop both call it.
pub(crate) const HOST_PAINT_STAND_DOWN_MS: u64 = 200;

impl Display {
    pub fn as_proto() -> WieJavaClassProto {
        WieJavaClassProto {
            name: "javax/microedition/lcdui/Display",
            parent_class: Some("java/lang/Object"),
            interfaces: vec![],
            methods: vec![
                JavaMethodProto::new("<init>", "()V", Self::init, Default::default()),
                JavaMethodProto::new(
                    "setCurrent",
                    "(Ljavax/microedition/lcdui/Displayable;)V",
                    Self::set_current,
                    Default::default(),
                ),
                JavaMethodProto::new(
                    "getCurrent",
                    "()Ljavax/microedition/lcdui/Displayable;",
                    Self::get_current,
                    Default::default(),
                ),
                JavaMethodProto::new("getWidth", "()I", Self::get_width, Default::default()),
                JavaMethodProto::new("getHeight", "()I", Self::get_height, Default::default()),
                JavaMethodProto::new("callSerially", "(Ljava/lang/Runnable;)V", Self::call_serially, Default::default()),
                JavaMethodProto::new("vibrate", "(I)Z", Self::vibrate, Default::default()),
                JavaMethodProto::new("isColor", "()Z", Self::is_color, Default::default()),
                JavaMethodProto::new("numColors", "()I", Self::num_colors, Default::default()),
                JavaMethodProto::new("numAlphaLevels", "()I", Self::num_alpha_levels, Default::default()),
                JavaMethodProto::new(
                    "getDisplay",
                    "(Ljavax/microedition/midlet/MIDlet;)Ljavax/microedition/lcdui/Display;",
                    Self::get_display,
                    MethodAccessFlags::STATIC,
                ),
                // wie private methods...
                JavaMethodProto::new("handlePaintEvent", "()V", Self::handle_paint_event, Default::default()),
                JavaMethodProto::new("handleKeyEvent", "(II)V", Self::handle_key_event, Default::default()),
                JavaMethodProto::new("handlePointerEvent", "(III)V", Self::handle_pointer_event, Default::default()),
                JavaMethodProto::new("handleNotifyEvent", "(III)V", Self::handle_notify_event, Default::default()),
                JavaMethodProto::new("setFullscreen", "(Z)V", Self::set_fullscreen, Default::default()),
                JavaMethodProto::new("repaint", "(IIII)V", Self::repaint, Default::default()),
                JavaMethodProto::new("disablePaint", "()V", Self::disable_paint, Default::default()),
            ],
            fields: vec![
                JavaFieldProto::new("isInFullScreenMode", "Z", Default::default()),
                JavaFieldProto::new("currentDisplayable", "Ljavax/microedition/lcdui/Displayable;", Default::default()),
                // The displayable last told it is showing - see `deliver_visibility`.
                JavaFieldProto::new("__wieNotifiedDisplayable", "Ljavax/microedition/lcdui/Displayable;", Default::default()),
                JavaFieldProto::new("screenImage", "Ljavax/microedition/lcdui/Image;", Default::default()),
                JavaFieldProto::new("screenGraphics", "Ljavax/microedition/lcdui/Graphics;", Default::default()),
                JavaFieldProto::new("width", "I", Default::default()),
                JavaFieldProto::new("height", "I", Default::default()),
                JavaFieldProto::new("paintDisabled", "Z", Default::default()),
                // Set while a paint is running, so serviceRepaints can service
                // a pending repaint by painting here and now without a title
                // that calls it from inside its own paint recursing.
                JavaFieldProto::new("__wiePainting", "Z", Default::default()),
                JavaFieldProto::new("__wieStandDownUntil", "J", Default::default()),
                // A repaint the title asked for while the host paint was stood
                // down, kept until the stand-down is over. See
                // `net.wie.EventQueue.getNextEvent`.
                JavaFieldProto::new("__wiePaintOwed", "Z", Default::default()),
                // When the oldest repaint not yet painted was asked for, or 0.
                // A serial call waits on it; see
                // `net.wie.EventQueue.serialWaitsOnPaint`.
                JavaFieldProto::new("__wieRepaintRequestedAt", "J", Default::default()),
            ],
            access_flags: Default::default(),
        }
    }

    async fn init(jvm: &Jvm, context: &mut WieJvmContext, mut this: ClassInstanceRef<Self>) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Display::<init>({this:?})");

        let _: () = jvm.invoke_special(&this, "java/lang/Object", "<init>", "()V", ()).await?;

        let (width, height) = {
            let platform = context.system().platform();
            let screen = platform.screen();
            (screen.width() as i32, screen.height() as i32)
        };

        jvm.put_field(&mut this, "width", "I", width).await?;
        jvm.put_field(&mut this, "height", "I", height).await?;

        let screen_image = jvm
            .invoke_static(
                "javax/microedition/lcdui/Image",
                "createImage",
                "(II)Ljavax/microedition/lcdui/Image;",
                (width, height),
            )
            .await?;
        let screen_graphics: ClassInstanceRef<Graphics> = jvm
            .invoke_virtual(&screen_image, "getGraphics", "()Ljavax/microedition/lcdui/Graphics;", ())
            .await?;

        jvm.put_field(&mut this, "screenImage", "Ljavax/microedition/lcdui/Image;", screen_image)
            .await?;
        jvm.put_field(&mut this, "screenGraphics", "Ljavax/microedition/lcdui/Graphics;", screen_graphics)
            .await?;

        Ok(())
    }

    async fn get_width(jvm: &Jvm, _context: &mut WieJvmContext, this: ClassInstanceRef<Self>) -> JvmResult<i32> {
        tracing::debug!("javax.microedition.lcdui.Display::getWidth({this:?})");

        let width = jvm.get_field(&this, "width", "I").await?;

        Ok(width)
    }

    async fn get_height(jvm: &Jvm, _context: &mut WieJvmContext, this: ClassInstanceRef<Self>) -> JvmResult<i32> {
        tracing::debug!("javax.microedition.lcdui.Display::getHeight({this:?})");

        let height = jvm.get_field(&this, "height", "I").await?;

        Ok(height)
    }

    async fn call_serially(
        jvm: &Jvm,
        _context: &mut WieJvmContext,
        this: ClassInstanceRef<Self>,
        event: ClassInstanceRef<Runnable>,
    ) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Display::callSerially({this:?}, {event:?})");

        let event_queue = jvm
            .invoke_static("net/wie/EventQueue", "getEventQueue", "()Lnet/wie/EventQueue;", ())
            .await?;
        let _: () = jvm
            .invoke_virtual(&event_queue, "callSerially", "(Ljava/lang/Runnable;)V", (event,))
            .await?;

        Ok(())
    }

    async fn set_current(
        jvm: &Jvm,
        _context: &mut WieJvmContext,
        mut this: ClassInstanceRef<Self>,
        displayable: ClassInstanceRef<Displayable>,
    ) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Display::setCurrent({this:?}, {displayable:?})");

        let old_displayable: ClassInstanceRef<Displayable> = jvm
            .get_field(&this, "currentDisplayable", "Ljavax/microedition/lcdui/Displayable;")
            .await?;

        if !old_displayable.is_null() {
            let _: () = jvm
                .invoke_virtual(&old_displayable, "setDisplay", "(Ljavax/microedition/lcdui/Display;)V", (None,))
                .await?;
        }

        jvm.put_field(
            &mut this,
            "currentDisplayable",
            "Ljavax/microedition/lcdui/Displayable;",
            displayable.clone(),
        )
        .await?;

        let _: () = jvm
            .invoke_virtual(&displayable, "setDisplay", "(Ljavax/microedition/lcdui/Display;)V", (this.clone(),))
            .await?;

        // `hideNotify` and `showNotify` are not called from here: MIDP's
        // `setCurrent` returns at once and the change takes effect later, on
        // the event thread - see `deliver_visibility`.

        let fullscreen_mode: bool = jvm.get_field(&displayable, "isInFullScreenMode", "Z").await?;
        jvm.put_field(&mut this, "isInFullScreenMode", "Z", fullscreen_mode).await?;

        let width: i32 = jvm.get_field(&this, "width", "I").await?;
        let height: i32 = jvm.get_field(&this, "height", "I").await?;

        let _: () = jvm.invoke_virtual(&this, "repaint", "(IIII)V", (0, 0, width, height)).await?;

        Ok(())
    }

    async fn get_current(jvm: &Jvm, _context: &mut WieJvmContext, this: ClassInstanceRef<Self>) -> JvmResult<ClassInstanceRef<Displayable>> {
        tracing::debug!("javax.microedition.lcdui.Display::getCurrent({this:?})");

        let current_displayable: ClassInstanceRef<Displayable> = jvm
            .get_field(&this, "currentDisplayable", "Ljavax/microedition/lcdui/Displayable;")
            .await?;

        Ok(current_displayable)
    }

    async fn get_display(jvm: &Jvm, _context: &mut WieJvmContext, midlet: ClassInstanceRef<MIDlet>) -> JvmResult<ClassInstanceRef<Self>> {
        tracing::debug!("javax.microedition.lcdui.Display::getDisplay({midlet:?})");

        let display = MIDlet::display(jvm, &midlet).await?;

        Ok(display)
    }

    async fn vibrate(_jvm: &Jvm, context: &mut WieJvmContext, this: ClassInstanceRef<Self>, duration: i32) -> JvmResult<bool> {
        tracing::debug!("javax.microedition.lcdui.Display::vibrate({this:?}, {duration})");

        context.system().platform().vibrate(duration.max(0) as u64, 100);

        Ok(true)
    }

    /// The handsets these titles ran on were colour, 65,536 colours (RGB565)
    /// with a full alpha channel for images. 0068397107 (SKT, an IrisXlet)
    /// asks `numColors` first thing in `startApp` and stopped on the missing
    /// method.
    async fn is_color(_jvm: &Jvm, _context: &mut WieJvmContext, this: ClassInstanceRef<Self>) -> JvmResult<bool> {
        tracing::debug!("javax.microedition.lcdui.Display::isColor({this:?})");

        Ok(true)
    }

    async fn num_colors(_jvm: &Jvm, _context: &mut WieJvmContext, this: ClassInstanceRef<Self>) -> JvmResult<i32> {
        tracing::debug!("javax.microedition.lcdui.Display::numColors({this:?})");

        Ok(65536)
    }

    async fn num_alpha_levels(_jvm: &Jvm, _context: &mut WieJvmContext, this: ClassInstanceRef<Self>) -> JvmResult<i32> {
        tracing::debug!("javax.microedition.lcdui.Display::numAlphaLevels({this:?})");

        Ok(256)
    }

    async fn repaint(
        jvm: &Jvm,
        context: &mut WieJvmContext,
        mut this: ClassInstanceRef<Self>,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Display::repaint({this:?}, {x}, {y}, {width}, {height})");

        let requested_at: i64 = jvm.get_field(&this, "__wieRepaintRequestedAt", "J").await?;
        if requested_at == 0 {
            let now = context.system().platform().now().raw() as i64;
            jvm.put_field(&mut this, "__wieRepaintRequestedAt", "J", now.max(1)).await?;
        }

        {
            let platform = context.system().platform();
            let screen = platform.screen();
            screen.request_redraw().unwrap();
        }

        // `repaint` only wakes the event queue; the paint runs on the event
        // thread. A title that drives its frame from a bare `while (...)
        // repaint();` loop (지혜의검's canvas thread) never sleeps, so without a
        // hand-off here its poll never returns and the event thread that would
        // service the paint never gets the CPU - the screen stays black. Yield
        // as a spinning wait would, so the paint runs and the spin does not peg
        // the host either.
        context.system().yield_now().await;

        Ok(())
    }

    /// Tells the displayables what `setCurrent` changed: the one that stopped
    /// showing gets `hideNotify` and the one now current gets `showNotify`.
    ///
    /// MIDP's `setCurrent` returns at once, and the switch - with these two
    /// calls - happens later, on the event thread. Run from inside
    /// `setCurrent`, on the caller's thread, they ran before the caller had
    /// carried on, and a title that does both in the same breath was undone
    /// by it: 다운타운 미니게임천국2 shows its name editor as a Canvas of its
    /// own, and when the name is confirmed it calls `setCurrent` back to its
    /// game Canvas and then hands its state machine "name entered". That
    /// Canvas's `showNotify` is the title's resume, which hands the same state
    /// machine "resumed" - so run inside `setCurrent`, it replaced "name
    /// entered" before the title read it, and the new name was dropped.
    ///
    /// So they are delivered here, before the next event the display serves:
    /// still before the new displayable's first paint, as MIDP promises and as
    /// a title that starts its loop in `showNotify` (센티멘탈러브) needs, but
    /// after the caller of `setCurrent` has gone on. Only the net change is
    /// told, once: a displayable already told it is showing is not told again
    /// (센티멘탈러브 must not have its loop started twice).
    async fn deliver_visibility(jvm: &Jvm, this: &ClassInstanceRef<Self>) -> JvmResult<()> {
        let current: ClassInstanceRef<Displayable> = jvm
            .get_field(this, "currentDisplayable", "Ljavax/microedition/lcdui/Displayable;")
            .await?;
        let notified: ClassInstanceRef<Displayable> = jvm
            .get_field(this, "__wieNotifiedDisplayable", "Ljavax/microedition/lcdui/Displayable;")
            .await?;

        let same = match (current.is_null(), notified.is_null()) {
            (true, true) => true,
            (false, false) => {
                jvm.invoke_virtual(&current, "equals", "(Ljava/lang/Object;)Z", (notified.clone(),))
                    .await?
            }
            _ => false,
        };
        if same {
            return Ok(());
        }

        // Recorded first, so a displayable that calls `setCurrent` or paints
        // from inside its own notification is not told twice.
        let mut this = this.clone();
        jvm.put_field(
            &mut this,
            "__wieNotifiedDisplayable",
            "Ljavax/microedition/lcdui/Displayable;",
            current.clone(),
        )
        .await?;

        if !notified.is_null() {
            let result: JvmResult<()> = jvm.invoke_virtual(&notified, "hideNotify", "()V", ()).await;
            if let Err(x) = result {
                Self::handle_exception(jvm, x).await?;
            }
        }
        if !current.is_null() {
            let result: JvmResult<()> = jvm.invoke_virtual(&current, "showNotify", "()V", ()).await;
            if let Err(x) = result {
                Self::handle_exception(jvm, x).await?;
            }
        }

        Ok(())
    }

    async fn handle_key_event(jvm: &Jvm, _context: &mut WieJvmContext, this: ClassInstanceRef<Self>, event_type: i32, code: i32) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Display::handleKeyEvent({this:?}, {event_type:?}, {code})");

        Self::deliver_visibility(jvm, &this).await?;

        let current_displayable: ClassInstanceRef<Displayable> = jvm
            .get_field(&this, "currentDisplayable", "Ljavax/microedition/lcdui/Displayable;")
            .await?;

        if !current_displayable.is_null() {
            let result: JvmResult<()> = jvm
                .invoke_virtual(&current_displayable, "handleKeyEvent", "(II)V", (event_type, code))
                .await;

            if let Err(x) = result {
                Self::handle_exception(jvm, x).await?;
            }
        }

        Ok(())
    }

    /// A touch, handed to the current displayable as a key is. `event_type`
    /// is the `POINT_*` value of [`wie_backend::PointerKind::wipi_type`].
    async fn handle_pointer_event(
        jvm: &Jvm,
        _context: &mut WieJvmContext,
        this: ClassInstanceRef<Self>,
        event_type: i32,
        x: i32,
        y: i32,
    ) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Display::handlePointerEvent({this:?}, {event_type}, {x}, {y})");

        Self::deliver_visibility(jvm, &this).await?;

        let current_displayable: ClassInstanceRef<Displayable> = jvm
            .get_field(&this, "currentDisplayable", "Ljavax/microedition/lcdui/Displayable;")
            .await?;

        if !current_displayable.is_null() {
            let result: JvmResult<()> = jvm
                .invoke_virtual(&current_displayable, "handlePointerEvent", "(III)V", (event_type, x, y))
                .await;

            if let Err(x) = result {
                Self::handle_exception(jvm, x).await?;
            }
        }

        Ok(())
    }

    async fn handle_paint_event(jvm: &Jvm, context: &mut WieJvmContext, this: ClassInstanceRef<Self>) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Display::handlePaintEvent({this:?})");

        Self::deliver_visibility(jvm, &this).await?;

        let current_displayable: ClassInstanceRef<Displayable> = jvm
            .get_field(&this, "currentDisplayable", "Ljavax/microedition/lcdui/Displayable;")
            .await?;

        let mut this = this.clone();
        jvm.put_field(&mut this, "__wieRepaintRequestedAt", "J", 0i64).await?;

        if !current_displayable.is_null() {
            jvm.put_field(&mut this, "__wiePainting", "Z", true).await?;

            let screen_graphics: ClassInstanceRef<Graphics> = jvm.get_field(&this, "screenGraphics", "Ljavax/microedition/lcdui/Graphics;").await?;

            // A title that composes each frame over a blank surface, and leaves
            // the rows it does not draw to whatever was there, needs that blank
            // surface made for it: the buffer keeps the last frame otherwise,
            // and its own earlier screen shows through the bands it does not
            // cover. See `wie_backend::quirks` (미니스포츠클럽's match HUD).
            if context.system().title_clears_screen_each_paint() {
                let width: i32 = jvm.get_field(&this, "width", "I").await?;
                let height: i32 = jvm.get_field(&this, "height", "I").await?;

                let _: () = jvm.invoke_virtual(&screen_graphics, "setClip", "(IIII)V", (0, 0, width, height)).await?;
                let _: () = jvm.invoke_virtual(&screen_graphics, "setColor", "(III)V", (0, 0, 0)).await?;
                let _: () = jvm.invoke_virtual(&screen_graphics, "fillRect", "(IIII)V", (0, 0, width, height)).await?;
            }

            // TODO draw title and bottom soft bar if not fullscreen

            let result: JvmResult<()> = jvm
                .invoke_virtual(
                    &current_displayable,
                    "handlePaintEvent",
                    "(Ljavax/microedition/lcdui/Graphics;)V",
                    (screen_graphics.clone(),),
                )
                .await;
            // A MIDP title paints from a clean origin each frame, so the
            // graphics is reset for the next paint. An SK-VM title instead keeps
            // its own translate and clip on the screen graphics between frames
            // and would have them zeroed out from under it. See
            // `System::title_owns_graphics_state`.
            if !context.system().title_owns_graphics_state() {
                let _: () = jvm.invoke_virtual(&screen_graphics, "reset", "()V", ()).await?;
            }
            // Cleared before the exception is handled, so a failing handler
            // cannot leave the flag standing and silence serviceRepaints for
            // the rest of the run. Nothing below re-enters the title's paint.
            jvm.put_field(&mut this, "__wiePainting", "Z", false).await?;

            if let Err(x) = result {
                Self::handle_exception(jvm, x).await?;

                // A paint that threw is painted again on the next frame, as it
                // would be on a runtime that paints every frame whether asked
                // or not (wfeature does). This host paints only when asked, so
                // a title whose loop waits on its own paint to finish was left
                // waiting for good: 얼라이브 loads its images a few at a time
                // inside `paint`, wakes its loop with `notify` as `paint`'s last
                // act, and its first paints draw an image it has not loaded
                // yet. That paint threw before the `notify`, the loop never
                // woke to ask for another, and the loading screen stayed up.
                context.system().platform().screen().request_redraw().unwrap();
            }

            // HACK: disable paint for clet apps, as they handle paint by themselves
            //
            // The flag covers a clet reached through `net.wie.CletWrapperCard`.
            // A title whose card is an ordinary one but whose drawing is still a
            // C engine - 던전앤파이터 격투가 pushes a plain `Card` subclass and
            // paints its splash from the engine - never sets it, and flushing
            // this screen image over the top is what painted that splash white.
            // `title_drives_lcd` is the same answer found the other way: the
            // emulator's tick has seen the title draw into the LCD itself.
            let disable_paint: bool = jvm.get_field(&this, "paintDisabled", "Z").await?;
            if !disable_paint && !context.system().title_drives_lcd() {
                let screen_image: ClassInstanceRef<Image> = jvm.get_field(&this, "screenImage", "Ljavax/microedition/lcdui/Image;").await?;
                let image = Image::image(jvm, &screen_image).await?;

                wie_backend::present(context.system(), &*image);
            }
            jvm.collect_garbage_when_due(context.system().platform().now().raw())?;
        }

        Ok(())
    }

    async fn handle_notify_event(
        jvm: &Jvm,
        _context: &mut WieJvmContext,
        this: ClassInstanceRef<Self>,
        r#type: i32,
        param1: i32,
        param2: i32,
    ) -> JvmResult<()> {
        tracing::debug!(
            "javax.microedition.lcdui.Display::handleNotifyEvent({this:?}, {}, {param1}, {param2})",
            r#type,
        );

        Self::deliver_visibility(jvm, &this).await?;

        let current_displayable: ClassInstanceRef<Displayable> = jvm
            .get_field(&this, "currentDisplayable", "Ljavax/microedition/lcdui/Displayable;")
            .await?;

        if !current_displayable.is_null() {
            let result: JvmResult<()> = jvm
                .invoke_virtual(&current_displayable, "handleNotifyEvent", "(III)V", (r#type, param1, param2))
                .await;

            if let Err(x) = result {
                Self::handle_exception(jvm, x).await?;
            }
        }

        Ok(())
    }

    pub async fn screen_graphics(jvm: &Jvm, this: &ClassInstanceRef<Self>) -> JvmResult<ClassInstanceRef<Graphics>> {
        jvm.get_field(this, "screenGraphics", "Ljavax/microedition/lcdui/Graphics;").await
    }

    async fn handle_exception(jvm: &Jvm, err: JavaError) -> JvmResult<()> {
        let JavaError::JavaException(x) = err;

        if jvm.is_instance(&*x, "java/lang/Error") {
            return Err(JavaError::JavaException(x));
        }

        let string_writer = jvm.new_class("java/io/StringWriter", "()V", ()).await?;
        let print_writer = jvm
            .new_class("java/io/PrintWriter", "(Ljava/io/Writer;)V", (string_writer.clone(),))
            .await?;

        let _: () = jvm
            .invoke_virtual(&x, "printStackTrace", "(Ljava/io/PrintWriter;)V", (print_writer,))
            .await?;

        let trace = jvm.invoke_virtual(&string_writer, "toString", "()Ljava/lang/String;", []).await?;
        let trace = JavaLangString::to_rust_string(jvm, &trace).await?;

        tracing::warn!("Exception while event handling: {trace}");

        Ok(())
    }

    async fn set_fullscreen(jvm: &Jvm, context: &mut WieJvmContext, mut this: ClassInstanceRef<Self>, fullscreen: bool) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Display::setFullscreen({this:?}, {fullscreen})");

        jvm.put_field(&mut this, "isInFullScreenMode", "Z", fullscreen).await?;

        let platform = context.system().platform();
        let screen = platform.screen();
        screen.request_redraw().unwrap();

        Ok(())
    }

    async fn disable_paint(jvm: &Jvm, _context: &mut WieJvmContext, mut this: ClassInstanceRef<Self>) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Display::disablePaint({this:?})");

        jvm.put_field(&mut this, "paintDisabled", "Z", true).await?;

        Ok(())
    }
}
