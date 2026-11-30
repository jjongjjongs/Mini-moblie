use alloc::vec;

use java_class_proto::{JavaFieldProto, JavaMethodProto};
use java_constants::ClassAccessFlags;
use jvm::{ClassInstanceRef, Jvm, Result as JvmResult};

use wie_backend::PointerKind;
use wie_jvm_support::{WieJavaClassProto, WieJvmContext};

use crate::classes::{
    javax::microedition::lcdui::{Display, Graphics, display::HOST_PAINT_STAND_DOWN_MS},
    net::wie::{
        KeyboardEventType, MIDPKeyCode, STD_KEY_CLEAR, STD_KEY_DOWN, STD_KEY_FIRE, STD_KEY_LEFT, STD_KEY_RIGHT, STD_KEY_SOFT1, STD_KEY_SOFT2,
        STD_KEY_UP,
    },
};

// abstract class javax.microedition.lcdui.Canvas
pub struct Canvas;

impl Canvas {
    pub fn as_proto() -> WieJavaClassProto {
        WieJavaClassProto {
            name: "javax/microedition/lcdui/Canvas",
            parent_class: Some("javax/microedition/lcdui/Displayable"),
            interfaces: vec![],
            methods: vec![
                JavaMethodProto::new("<init>", "()V", Self::init, Default::default()),
                JavaMethodProto::new("repaint", "()V", Self::repaint, Default::default()),
                JavaMethodProto::new("repaint", "(IIII)V", Self::repaint_with_area, Default::default()),
                JavaMethodProto::new("serviceRepaints", "()V", Self::service_repaints, Default::default()),
                JavaMethodProto::new_abstract("paint", "(Ljavax/microedition/lcdui/Graphics;)V", Default::default()),
                JavaMethodProto::new("getGameAction", "(I)I", Self::get_game_action, Default::default()),
                JavaMethodProto::new("keyPressed", "(I)V", Self::key_pressed, Default::default()),
                JavaMethodProto::new("keyRepeated", "(I)V", Self::key_repeated, Default::default()),
                JavaMethodProto::new("keyReleased", "(I)V", Self::key_released, Default::default()),
                JavaMethodProto::new("pointerPressed", "(II)V", Self::pointer_pressed, Default::default()),
                JavaMethodProto::new("pointerReleased", "(II)V", Self::pointer_released, Default::default()),
                JavaMethodProto::new("pointerDragged", "(II)V", Self::pointer_dragged, Default::default()),
                JavaMethodProto::new("hasPointerEvents", "()Z", Self::has_pointer_events, Default::default()),
                JavaMethodProto::new("hasPointerMotionEvents", "()Z", Self::has_pointer_events, Default::default()),
                JavaMethodProto::new("setFullScreenMode", "(Z)V", Self::set_full_screen_mode, Default::default()),
                JavaMethodProto::new("sizeChanged", "(II)V", Self::size_changed, Default::default()),
                JavaMethodProto::new("isDoubleBuffered", "()Z", Self::is_double_buffered, Default::default()),
                JavaMethodProto::new("getWidth", "()I", Self::get_width, Default::default()),
                JavaMethodProto::new("getHeight", "()I", Self::get_height, Default::default()),
                JavaMethodProto::new("showNotify", "()V", Self::show_notify, Default::default()),
                JavaMethodProto::new("hideNotify", "()V", Self::hide_notify, Default::default()),
                // wie private methods
                JavaMethodProto::new("handleKeyEvent", "(II)V", Self::handle_key_event, Default::default()),
                JavaMethodProto::new("handlePointerEvent", "(III)V", Self::handle_pointer_event, Default::default()),
                JavaMethodProto::new(
                    "handlePaintEvent",
                    "(Ljavax/microedition/lcdui/Graphics;)V",
                    Self::handle_paint_event,
                    Default::default(),
                ),
            ],
            fields: vec![
                // The region a title asked to have repainted, in canvas
                // coordinates, unioned across the `repaint` calls made since
                // the last paint. A width at or below zero means "the whole
                // canvas": either nothing has been asked for, or a caller asked
                // for everything. See `take_dirty_region`.
                JavaFieldProto::new("__wieDirtyX", "I", Default::default()),
                JavaFieldProto::new("__wieDirtyY", "I", Default::default()),
                JavaFieldProto::new("__wieDirtyWidth", "I", Default::default()),
                JavaFieldProto::new("__wieDirtyHeight", "I", Default::default()),
            ],
            access_flags: ClassAccessFlags::ABSTRACT,
        }
    }

    async fn init(jvm: &Jvm, _context: &mut WieJvmContext, this: ClassInstanceRef<Self>) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Canvas::<init>({this:?})");

        let _: () = jvm
            .invoke_special(&this, "javax/microedition/lcdui/Displayable", "<init>", "()V", ())
            .await?;

        Ok(())
    }

    /// `getWidth`/`getHeight` live on Displayable, but a title that subclasses
    /// Canvas and overrides them reaches its size with `super.getWidth()` -
    /// which compiles to `invokespecial Canvas.getWidth`, resolved against
    /// Canvas's own method table. Declaring them here, forwarding to the
    /// Displayable body, lets that resolve. 삼국지연의 (tk.Kingdoms) overrides
    /// getHeight and calls super from it, and died with NoSuchMethodError when
    /// Canvas had no getHeight of its own.
    async fn get_width(jvm: &Jvm, _: &mut WieJvmContext, this: ClassInstanceRef<Self>) -> JvmResult<i32> {
        tracing::debug!("javax.microedition.lcdui.Canvas::getWidth({this:?})");

        jvm.invoke_special(&this, "javax/microedition/lcdui/Displayable", "getWidth", "()I", ())
            .await
    }

    async fn get_height(jvm: &Jvm, _: &mut WieJvmContext, this: ClassInstanceRef<Self>) -> JvmResult<i32> {
        tracing::debug!("javax.microedition.lcdui.Canvas::getHeight({this:?})");

        jvm.invoke_special(&this, "javax/microedition/lcdui/Displayable", "getHeight", "()I", ())
            .await
    }

    /// MIDP declares these on `Canvas` itself, and a title's own override that
    /// calls `super.showNotify()` names `Canvas` as where to find it.
    /// 0090650627 and 0068397107 (SKT) stopped on the first paint with no
    /// such method; what `Displayable` does - nothing - is what is done.
    async fn show_notify(jvm: &Jvm, _: &mut WieJvmContext, this: ClassInstanceRef<Self>) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Canvas::showNotify({this:?})");

        jvm.invoke_special(&this, "javax/microedition/lcdui/Displayable", "showNotify", "()V", ())
            .await
    }

    async fn hide_notify(jvm: &Jvm, _: &mut WieJvmContext, this: ClassInstanceRef<Self>) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Canvas::hideNotify({this:?})");

        jvm.invoke_special(&this, "javax/microedition/lcdui/Displayable", "hideNotify", "()V", ())
            .await
    }

    async fn repaint(jvm: &Jvm, _: &mut WieJvmContext, this: ClassInstanceRef<Self>) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Canvas::repaint({this:?})");

        Self::mark_dirty(jvm, &this, 0, 0, -1, -1).await?;

        let display: ClassInstanceRef<Display> = jvm.get_field(&this, "currentDisplay", "Ljavax/microedition/lcdui/Display;").await?;
        if display.is_null() {
            // Not on the screen yet, so there is nobody to ask - the region
            // just recorded is what the first paint will cover. 바이러스's card
            // asks for one from `showNotify`, which `pushCard` calls before the
            // canvas has been made current.
            return Ok(());
        }

        let _: () = jvm.invoke_virtual(&display, "repaint", "(IIII)V", (0, 0, -1, -1)).await?;

        Ok(())
    }

    /// Adds one requested region to what the next paint has to cover.
    ///
    /// A paint pass is asynchronous - `repaint` only wakes the event queue - so
    /// several requests can pile up before it runs, and it has to cover all of
    /// them. A request that is not a positive rectangle means "everything", and
    /// once everything is pending nothing narrows it again.
    async fn mark_dirty(jvm: &Jvm, this: &ClassInstanceRef<Self>, x: i32, y: i32, width: i32, height: i32) -> JvmResult<()> {
        let mut this = this.clone();

        let pending_width: i32 = jvm.get_field(&this, "__wieDirtyWidth", "I").await?;
        let pending_height: i32 = jvm.get_field(&this, "__wieDirtyHeight", "I").await?;
        let everything_pending = pending_width <= 0 || pending_height <= 0;

        if width <= 0 || height <= 0 {
            jvm.put_field(&mut this, "__wieDirtyWidth", "I", -1).await?;
            jvm.put_field(&mut this, "__wieDirtyHeight", "I", -1).await?;

            return Ok(());
        }

        if everything_pending {
            // Nothing was pending: this request is the whole of it. (A pending
            // "everything" stays that way, and is handled by the branch below.)
            let nothing_pending = pending_width == 0 && pending_height == 0;
            if nothing_pending {
                jvm.put_field(&mut this, "__wieDirtyX", "I", x).await?;
                jvm.put_field(&mut this, "__wieDirtyY", "I", y).await?;
                jvm.put_field(&mut this, "__wieDirtyWidth", "I", width).await?;
                jvm.put_field(&mut this, "__wieDirtyHeight", "I", height).await?;
            }

            return Ok(());
        }

        let pending_x: i32 = jvm.get_field(&this, "__wieDirtyX", "I").await?;
        let pending_y: i32 = jvm.get_field(&this, "__wieDirtyY", "I").await?;

        let left = pending_x.min(x);
        let top = pending_y.min(y);
        let right = pending_x.saturating_add(pending_width).max(x.saturating_add(width));
        let bottom = pending_y.saturating_add(pending_height).max(y.saturating_add(height));

        jvm.put_field(&mut this, "__wieDirtyX", "I", left).await?;
        jvm.put_field(&mut this, "__wieDirtyY", "I", top).await?;
        jvm.put_field(&mut this, "__wieDirtyWidth", "I", right - left).await?;
        jvm.put_field(&mut this, "__wieDirtyHeight", "I", bottom - top).await?;

        Ok(())
    }

    async fn repaint_with_area(
        jvm: &Jvm,
        _context: &mut WieJvmContext,
        this: ClassInstanceRef<Self>,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Canvas::repaint({this:?}, {x}, {y}, {width}, {height})");

        Self::mark_dirty(jvm, &this, x, y, width, height).await?;

        let display: ClassInstanceRef<Display> = jvm.get_field(&this, "currentDisplay", "Ljavax/microedition/lcdui/Display;").await?;
        if display.is_null() {
            // See `repaint`: a canvas that is not on the screen has nothing to
            // ask, and keeps the region for its first paint.
            return Ok(());
        }

        let _: () = jvm.invoke_virtual(&display, "repaint", "(IIII)V", (x, y, width, height)).await?;

        Ok(())
    }

    /// Service what is already pending, and block until it is done.
    ///
    /// 액션퍼즐패밀리1 draws a frame, calls `repaint(0, 0, 240, 320)` and then
    /// this, which is the ordinary MIDP idiom for "and put it on the screen
    /// before I go on". Two things were wrong with answering it by asking for
    /// another repaint: the request went through `repaint()` with an empty
    /// rectangle, which `mark_dirty` reads as a demand for the whole canvas, so
    /// the region the title asked for was thrown away; and it returned without
    /// painting, so the title ran ahead of the display and drew its next frame
    /// over one that had never been shown. That is what the flicker was.
    async fn service_repaints(jvm: &Jvm, context: &mut WieJvmContext, this: ClassInstanceRef<Self>) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Canvas::serviceRepaints({this:?})");

        let display: ClassInstanceRef<Display> = jvm.get_field(&this, "currentDisplay", "Ljavax/microedition/lcdui/Display;").await?;
        if display.is_null() {
            return Ok(());
        }

        // Painting here and now is what "service" means: the title draws a
        // frame, asks for it, and carries on only once it is on the screen.
        // Returning without painting let it run ahead of the display, drawing
        // the next frame over one that had not been shown yet.
        let painting: bool = jvm.get_field(&display, "__wiePainting", "Z").await?;
        if painting {
            // Called from inside a paint. Servicing it here would re-enter that
            // paint, so the pending request is left for the one already running.
            return Ok(());
        }

        let _: () = jvm.invoke_virtual(&display, "handlePaintEvent", "()V", ()).await?;

        // The guest is painting its own frames, so the host's paint stands down
        // for a while - beside this one it would be a step the title did not take.
        let until = context.system().platform().now().raw() + HOST_PAINT_STAND_DOWN_MS;
        jvm.put_field(&mut display.clone(), "__wieStandDownUntil", "J", until as i64).await
    }

    async fn get_game_action(_: &Jvm, context: &mut WieJvmContext, this: ClassInstanceRef<Self>, key: i32) -> JvmResult<i32> {
        tracing::debug!("javax.microedition.lcdui.Canvas::getGameAction({this:?}, {key})");

        // When the platform delivers the standard negative nav codes, map those
        // back; the SK-VM positive table's -1 (`HANGUP`) would otherwise shadow
        // `KEY_UP`, so the two conventions are read apart, not merged.
        if context.system().midp_uses_standard_key_codes() {
            let action = match key {
                STD_KEY_UP => 1,    // UP
                STD_KEY_DOWN => 6,  // DOWN
                STD_KEY_LEFT => 2,  // LEFT
                STD_KEY_RIGHT => 5, // RIGHT
                STD_KEY_FIRE => 8,  // FIRE
                // A title that drives its own soft keys (no MIDP commands)
                // reads them through getGameAction as GAME_C and GAME_D, the two
                // actions a handset reserves for its soft keys. 다운타운
                // 미니게임천국2 switches on exactly those for its menu entry and
                // list paging, so with the soft keys answering 0 (no action) its
                // L and R buttons did nothing. Without this they were dead for
                // every such title.
                STD_KEY_SOFT1 => 11, // GAME_C (left soft key)
                STD_KEY_SOFT2 => 12, // GAME_D (right soft key)
                // The handset's clear/C key. A title of this kind reads it as
                // GAME_B, the action it steps back out of a menu on - 다운타운
                // 미니게임천국2 treats GAME_B the same as FIRE throughout, so its
                // 게임방법/환경설정/랭킹 screens all return to the menu on it. With
                // the key answering 0 the dedicated 뒤로가기 button did nothing;
                // it was dead for every such title, whereas a title that wants
                // the clear key for text still reads the raw code in keyPressed.
                STD_KEY_CLEAR => 10, // GAME_B (clear / back key)
                _ => 0,
            };

            return Ok(action);
        }

        let action = match MIDPKeyCode::from_raw(key) {
            Some(MIDPKeyCode::UP) => 1,    // UP
            Some(MIDPKeyCode::DOWN) => 6,  // DOWN
            Some(MIDPKeyCode::LEFT) => 2,  // LEFT
            Some(MIDPKeyCode::RIGHT) => 5, // RIGHT
            Some(MIDPKeyCode::FIRE) => 8,  // FIRE,
            _ => 0,
        };

        Ok(action)
    }

    async fn key_pressed(_: &Jvm, _: &mut WieJvmContext, this: ClassInstanceRef<Self>, key: i32) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Canvas::keyPressed({this:?}, {key})");

        Ok(())
    }

    async fn key_repeated(_: &Jvm, _: &mut WieJvmContext, this: ClassInstanceRef<Self>, key: i32) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Canvas::keyRepeated({this:?}, {key})");

        Ok(())
    }

    async fn key_released(_: &Jvm, _: &mut WieJvmContext, this: ClassInstanceRef<Self>, key: i32) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Canvas::keyReleased({this:?}, {key})");

        Ok(())
    }

    /// MIDP 2.0's notice that the canvas changed size. A title overrides it
    /// and calls up to it; here, as on a handset, there is nothing behind it.
    async fn size_changed(_: &Jvm, _: &mut WieJvmContext, this: ClassInstanceRef<Self>, width: i32, height: i32) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Canvas::sizeChanged({this:?}, {width}, {height})");

        Ok(())
    }

    async fn set_full_screen_mode(jvm: &Jvm, _: &mut WieJvmContext, mut this: ClassInstanceRef<Self>, mode: bool) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Canvas::setFullScreenMode({this:?}, {mode})");

        let previous_mode: bool = jvm.get_field(&this, "isInFullScreenMode", "Z").await?;
        if previous_mode == mode {
            return Ok(());
        }

        let display: ClassInstanceRef<Display> = jvm.get_field(&this, "currentDisplay", "Ljavax/microedition/lcdui/Display;").await?;
        if !display.is_null() {
            let _: () = jvm.invoke_virtual(&display, "setFullscreen", "(Z)V", (mode,)).await?;
        }

        jvm.put_field(&mut this, "isInFullScreenMode", "Z", mode).await?;

        Ok(())
    }

    async fn is_double_buffered(_: &Jvm, _: &mut WieJvmContext, this: ClassInstanceRef<Self>) -> JvmResult<bool> {
        tracing::warn!("stub javax.microedition.lcdui.Canvas::isDoubleBuffered({this:?})");

        Ok(true)
    }

    async fn handle_key_event(jvm: &Jvm, _context: &mut WieJvmContext, this: ClassInstanceRef<Self>, event_type: i32, code: i32) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Canvas::handleKeyEvent({this:?}, {event_type}, {code})");

        let event_type = if let Some(event_type) = KeyboardEventType::from_raw(event_type) {
            event_type
        } else {
            return Err(jvm.exception("java/lang/IllegalArgumentException", "Invalid keyboard event type").await);
        };

        let _: () = match event_type {
            KeyboardEventType::KeyPressed => jvm.invoke_virtual(&this, "keyPressed", "(I)V", (code,)).await,
            KeyboardEventType::KeyReleased => jvm.invoke_virtual(&this, "keyReleased", "(I)V", (code,)).await,
            KeyboardEventType::KeyRepeated => jvm.invoke_virtual(&this, "keyRepeated", "(I)V", (code,)).await,
            _ => unimplemented!(),
        }?;

        Ok(())
    }

    async fn pointer_pressed(_: &Jvm, _: &mut WieJvmContext, this: ClassInstanceRef<Self>, x: i32, y: i32) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Canvas::pointerPressed({this:?}, {x}, {y})");

        Ok(())
    }

    async fn pointer_released(_: &Jvm, _: &mut WieJvmContext, this: ClassInstanceRef<Self>, x: i32, y: i32) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Canvas::pointerReleased({this:?}, {x}, {y})");

        Ok(())
    }

    async fn pointer_dragged(_: &Jvm, _: &mut WieJvmContext, this: ClassInstanceRef<Self>, x: i32, y: i32) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Canvas::pointerDragged({this:?}, {x}, {y})");

        Ok(())
    }

    /// Whether the handset has a touch screen: whatever the player set for
    /// this title (see [`wie_backend::touch_enabled`]). Motion is reported
    /// whenever touch is, so this answers `hasPointerMotionEvents` as well.
    async fn has_pointer_events(_: &Jvm, _: &mut WieJvmContext, this: ClassInstanceRef<Self>) -> JvmResult<bool> {
        let enabled = wie_backend::touch_enabled();
        tracing::debug!("javax.microedition.lcdui.Canvas::hasPointerEvents({this:?}) -> {enabled}");

        Ok(enabled)
    }

    /// A touch, to the `pointerPressed`/`Released`/`Dragged` the title
    /// overrides.
    async fn handle_pointer_event(
        jvm: &Jvm,
        _context: &mut WieJvmContext,
        this: ClassInstanceRef<Self>,
        event_type: i32,
        x: i32,
        y: i32,
    ) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Canvas::handlePointerEvent({this:?}, {event_type}, {x}, {y})");

        let method = match PointerKind::from_wipi_type(event_type) {
            Some(PointerKind::Pressed) => "pointerPressed",
            Some(PointerKind::Released) => "pointerReleased",
            Some(PointerKind::Dragged) => "pointerDragged",
            None => return Ok(()),
        };

        jvm.invoke_virtual(&this, method, "(II)V", (x, y)).await
    }

    async fn handle_paint_event(
        jvm: &Jvm,
        _context: &mut WieJvmContext,
        this: ClassInstanceRef<Self>,
        graphics: ClassInstanceRef<Graphics>,
    ) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.Canvas::handlePaintEvent({this:?}, {graphics:?})");

        let _: () = jvm
            .invoke_virtual(&this, "paint", "(Ljavax/microedition/lcdui/Graphics;)V", (graphics,))
            .await?;

        Ok(())
    }
}
