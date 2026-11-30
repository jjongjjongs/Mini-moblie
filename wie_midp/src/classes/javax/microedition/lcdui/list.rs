use alloc::vec;

use java_class_proto::{JavaFieldProto, JavaMethodProto};
use java_runtime::classes::java::{lang::String, util::Vector};
use jvm::{Array, ClassInstanceRef, Jvm, Result as JvmResult};

use wie_jvm_support::{WieJavaClassProto, WieJvmContext};

use crate::classes::javax::microedition::lcdui::Image;

// class javax.microedition.lcdui.List
//
// The menu screen of MIDP's high-level UI. Nothing here shows one: what is kept
// is its items, so a title that builds a list and reads it back gets what it put
// in. Love Hunter eros (SKVM) builds one in its canvas's constructor and never
// shows it, and stopped on the class not being there at all.
pub struct List;

impl List {
    pub fn as_proto() -> WieJavaClassProto {
        WieJavaClassProto {
            name: "javax/microedition/lcdui/List",
            parent_class: Some("javax/microedition/lcdui/Screen"),
            interfaces: vec![],
            methods: vec![
                JavaMethodProto::new("<init>", "(Ljava/lang/String;I)V", Self::init, Default::default()),
                JavaMethodProto::new(
                    "<init>",
                    "(Ljava/lang/String;I[Ljava/lang/String;[Ljavax/microedition/lcdui/Image;)V",
                    Self::init_with_items,
                    Default::default(),
                ),
                JavaMethodProto::new(
                    "append",
                    "(Ljava/lang/String;Ljavax/microedition/lcdui/Image;)I",
                    Self::append,
                    Default::default(),
                ),
                JavaMethodProto::new("size", "()I", Self::size, Default::default()),
                JavaMethodProto::new("getString", "(I)Ljava/lang/String;", Self::get_string, Default::default()),
                JavaMethodProto::new("deleteAll", "()V", Self::delete_all, Default::default()),
                JavaMethodProto::new("getSelectedIndex", "()I", Self::get_selected_index, Default::default()),
                JavaMethodProto::new("setSelectedIndex", "(IZ)V", Self::set_selected_index, Default::default()),
            ],
            fields: vec![
                JavaFieldProto::new("items", "Ljava/util/Vector;", Default::default()),
                JavaFieldProto::new("selected", "I", Default::default()),
            ],
            access_flags: Default::default(),
        }
    }

    async fn init(
        jvm: &Jvm,
        _context: &mut WieJvmContext,
        mut this: ClassInstanceRef<Self>,
        title: ClassInstanceRef<String>,
        kind: i32,
    ) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.List::<init>({this:?}, {title:?}, {kind})");

        let _: () = jvm.invoke_special(&this, "javax/microedition/lcdui/Screen", "<init>", "()V", ()).await?;

        let items = jvm.new_class("java/util/Vector", "()V", ()).await?;
        jvm.put_field(&mut this, "items", "Ljava/util/Vector;", items).await?;

        Ok(())
    }

    async fn init_with_items(
        jvm: &Jvm,
        context: &mut WieJvmContext,
        this: ClassInstanceRef<Self>,
        title: ClassInstanceRef<String>,
        kind: i32,
        strings: ClassInstanceRef<Array<String>>,
        images: ClassInstanceRef<Array<Image>>,
    ) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.List::<init>({this:?}, {title:?}, {kind}, {strings:?}, {images:?})");

        Self::init(jvm, context, this.clone(), title, kind).await?;

        if !strings.is_null() {
            let count = jvm.array_length(&strings).await?;
            let strings: alloc::vec::Vec<ClassInstanceRef<String>> = jvm.load_array(&strings, 0, count).await?;
            for string in strings {
                Self::append(jvm, context, this.clone(), string, None.into()).await?;
            }
        }

        Ok(())
    }

    async fn items(jvm: &Jvm, this: &ClassInstanceRef<Self>) -> JvmResult<ClassInstanceRef<Vector>> {
        jvm.get_field(this, "items", "Ljava/util/Vector;").await
    }

    async fn append(
        jvm: &Jvm,
        _context: &mut WieJvmContext,
        this: ClassInstanceRef<Self>,
        string: ClassInstanceRef<String>,
        image: ClassInstanceRef<Image>,
    ) -> JvmResult<i32> {
        tracing::debug!("javax.microedition.lcdui.List::append({this:?}, {string:?}, {image:?})");

        let items = Self::items(jvm, &this).await?;
        let _: bool = jvm.invoke_virtual(&items, "add", "(Ljava/lang/Object;)Z", (string,)).await?;
        let size: i32 = jvm.invoke_virtual(&items, "size", "()I", ()).await?;

        Ok(size - 1)
    }

    async fn size(jvm: &Jvm, _context: &mut WieJvmContext, this: ClassInstanceRef<Self>) -> JvmResult<i32> {
        tracing::debug!("javax.microedition.lcdui.List::size({this:?})");

        let items = Self::items(jvm, &this).await?;
        jvm.invoke_virtual(&items, "size", "()I", ()).await
    }

    async fn get_string(jvm: &Jvm, _context: &mut WieJvmContext, this: ClassInstanceRef<Self>, index: i32) -> JvmResult<ClassInstanceRef<String>> {
        tracing::debug!("javax.microedition.lcdui.List::getString({this:?}, {index})");

        let items = Self::items(jvm, &this).await?;
        jvm.invoke_virtual(&items, "elementAt", "(I)Ljava/lang/Object;", (index,)).await
    }

    async fn delete_all(jvm: &Jvm, _context: &mut WieJvmContext, this: ClassInstanceRef<Self>) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.List::deleteAll({this:?})");

        let items = Self::items(jvm, &this).await?;
        jvm.invoke_virtual(&items, "removeAllElements", "()V", ()).await
    }

    async fn get_selected_index(jvm: &Jvm, _context: &mut WieJvmContext, this: ClassInstanceRef<Self>) -> JvmResult<i32> {
        tracing::debug!("javax.microedition.lcdui.List::getSelectedIndex({this:?})");

        let items = Self::items(jvm, &this).await?;
        let size: i32 = jvm.invoke_virtual(&items, "size", "()I", ()).await?;
        if size == 0 {
            return Ok(-1);
        }

        jvm.get_field(&this, "selected", "I").await
    }

    async fn set_selected_index(
        jvm: &Jvm,
        _context: &mut WieJvmContext,
        mut this: ClassInstanceRef<Self>,
        index: i32,
        selected: bool,
    ) -> JvmResult<()> {
        tracing::debug!("javax.microedition.lcdui.List::setSelectedIndex({this:?}, {index}, {selected})");

        if selected {
            jvm.put_field(&mut this, "selected", "I", index).await?;
        }

        Ok(())
    }
}
