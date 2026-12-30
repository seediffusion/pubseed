//! The app's dialogs: sign in, settings, search, and simple messages.

use super::*;
use crate::acc;
use crate::config::{Appearance, CloseAction};
use crate::sounds::SOUNDS;

const SKIP_CHOICES: [u32; 4] = [5, 10, 15, 30];

pub fn message(app: &App, title: &str, text: &str) {
    let dialog = MessageDialog::builder(&app.w.frame, text, title)
        .with_style(MessageDialogStyle::OK | MessageDialogStyle::IconInformation)
        .build();
    app.modal(|| dialog.show_modal());
}

/// Asks before something that cannot be undone. No is the default, so
/// pressing Enter by reflex does not do it.
pub fn confirm(app: &App, title: &str, question: &str) -> bool {
    let dialog = MessageDialog::builder(&app.w.frame, question, title)
        .with_style(
            MessageDialogStyle::YesNo
                | MessageDialogStyle::NoDefault
                | MessageDialogStyle::IconQuestion,
        )
        .build();
    app.modal(|| dialog.show_modal()) == ID_YES
}

/// Opens a link from someone's comment or message in the browser, once the
/// user has seen where it goes. The wording is Ramblio's.
pub fn open_link(app: &App, url: &str) {
    let dialog = MessageDialog::builder(
        &app.w.frame,
        &format!("You are about to open an external link:\n\n{url}"),
        "External link warning",
    )
    .with_style(
        MessageDialogStyle::OK | MessageDialogStyle::Cancel | MessageDialogStyle::IconWarning,
    )
    .build();
    dialog.set_ok_cancel_labels("Open link", "Cancel");
    if app.modal(|| dialog.show_modal()) == ID_OK
        && !wxdragon::utils::launch_default_browser(
            url,
            wxdragon::utils::BrowserLaunchFlags::Default,
        )
    {
        app.notify("Couldn't open the link");
    }
}

/// Asks whether closing the window keeps Pubseed running or exits, as Ramblio
/// does, and remembers the answer if told to. `None` if cancelled.
pub fn ask_close(app: &App) -> Option<CloseAction> {
    let form = Form::new(app, "Close Pubseed");
    form.label(
        "Keep Pubseed running in the notification area? Anything playing keeps going.",
    );
    let remember = CheckBox::builder(&form.panel)
        .with_label("Don't ask again")
        .build();
    let row = BoxSizer::builder(Orientation::Horizontal).build();
    let button = |label: &str, id| {
        let button = Button::builder(&form.panel)
            .with_label(label)
            .with_id(id)
            .build();
        row.add(&button, 0, SizerFlag::All, 8);
        button
    };
    let keep = button("&Keep running", ID_YES);
    let exit = button("E&xit", ID_NO);
    button("Cancel", ID_CANCEL);
    let dialog = form.dialog;
    keep.on_click(move |_| dialog.end_modal(ID_YES));
    exit.on_click(move |_| dialog.end_modal(ID_NO));
    keep.set_default();
    form.sizer.add(&remember, 0, SizerFlag::All, 8);
    form.sizer.add_sizer(&row, 0, SizerFlag::AlignRight, 0);
    form.panel.set_sizer(form.sizer, true);
    let outer = BoxSizer::builder(Orientation::Vertical).build();
    outer.add(&form.panel, 1, SizerFlag::Expand, 0);
    dialog.set_sizer_and_fit(outer, true);
    keep.set_focus();
    let action = match app.modal(|| dialog.show_modal()) {
        ID_YES => Some(CloseAction::KeepRunning),
        ID_NO => Some(CloseAction::Exit),
        _ => None,
    };
    if let Some(action) = action
        && remember.get_value()
    {
        app.cfg.borrow_mut().close_action = action;
        app.cfg.borrow().save();
    }
    dialog.destroy();
    action
}

pub fn search(app: &Rc<App>) {
    let dialog = TextEntryDialog::builder(&app.w.frame, "Search for audios", "Search").build();
    if app.modal(|| dialog.show_modal()) != ID_OK {
        return;
    }
    let text = dialog.get_value().unwrap_or_default().trim().to_string();
    if text.chars().count() < 3 {
        app.notify("Type at least 3 characters to search");
    } else {
        pages::open(app, app.current_tab(), Kind::Feed(Source::Search(text)));
    }
}

/// A dialog's panel, its sizer, and helpers for labelled controls on it.
struct Form {
    dialog: Dialog,
    panel: Panel,
    sizer: BoxSizer,
}

impl Form {
    fn new(app: &App, title: &str) -> Self {
        let dialog = Dialog::builder(&app.w.frame, title).build();
        let panel = Panel::builder(&dialog).build();
        Self {
            dialog,
            panel,
            sizer: BoxSizer::builder(Orientation::Vertical).build(),
        }
    }

    fn label(&self, text: &str) {
        let label = StaticText::builder(&self.panel).with_label(text).build();
        self.sizer.add(
            &label,
            0,
            SizerFlag::Left | SizerFlag::Right | SizerFlag::Top,
            8,
        );
    }

    fn add(&self, control: &impl WxWidget, name: &str) {
        acc::name(control, name);
        self.sizer
            .add(control, 0, SizerFlag::Expand | SizerFlag::All, 8);
    }

    fn text(&self, name: &str, style: TextCtrlStyle) -> TextCtrl {
        self.label(name);
        let text = TextCtrl::builder(&self.panel)
            .with_style(style)
            .with_size(Size::new(340, -1))
            .build();
        self.add(&text, name);
        text
    }

    fn choice(&self, name: &str, choices: Vec<String>, selected: usize) -> Choice {
        self.label(name);
        let choice = Choice::builder(&self.panel)
            .with_choices(choices)
            .with_selection(Some(selected as u32))
            .build();
        self.add(&choice, name);
        choice
    }

    /// Adds the confirm and Cancel buttons and runs the dialog. Enter presses
    /// the confirm button and Escape cancels. Returns whether it was confirmed.
    fn run(&self, app: &App, confirm: &str, focus: &impl WxWidget) -> bool {
        let row = BoxSizer::builder(Orientation::Horizontal).build();
        let ok = Button::builder(&self.panel)
            .with_label(confirm)
            .with_id(ID_OK)
            .build();
        let cancel = Button::builder(&self.panel)
            .with_label("Cancel")
            .with_id(ID_CANCEL)
            .build();
        ok.set_default();
        row.add(&ok, 0, SizerFlag::All, 8);
        row.add(&cancel, 0, SizerFlag::All, 8);
        self.sizer.add_sizer(&row, 0, SizerFlag::AlignRight, 0);
        self.panel.set_sizer(self.sizer, true);
        let outer = BoxSizer::builder(Orientation::Vertical).build();
        outer.add(&self.panel, 1, SizerFlag::Expand, 0);
        self.dialog.set_sizer_and_fit(outer, true);
        focus.set_focus();
        app.modal(|| self.dialog.show_modal()) == ID_OK
    }
}

/// Asks for an audio's new title and description. `None` if cancelled.
pub fn edit_audio(app: &App, audio: &Audio, remaining: Option<i64>) -> Option<(String, String)> {
    let form = Form::new(app, "Edit audio");
    let title = form.text("Title", TextCtrlStyle::Default);
    title.set_max_length(120);
    title.set_value(&audio.title);
    let description_name = if app.api().has(Feature::NoDescription) {
        "Description (optional)"
    } else {
        "Description"
    };
    form.label(description_name);
    let description = TextCtrl::builder(&form.panel)
        .with_style(TextCtrlStyle::MultiLine)
        .with_size(Size::new(340, 160))
        .build();
    description.set_max_length(5000);
    description.set_value(&audio.description);
    form.add(&description, description_name);
    if let Some(remaining) = remaining {
        form.label(&format!(
            "You can edit this {remaining} more time{}.",
            if remaining == 1 { "" } else { "s" }
        ));
    }
    let confirmed = form.run(app, "Save", &title);
    let result = (
        title.get_value().trim().to_string(),
        description.get_value().trim().to_string(),
    );
    form.dialog.destroy();
    confirmed.then_some(result)
}

pub fn sign_in(app: &Rc<App>) {
    if app.api().network() == Network::AnyAudio {
        sign_in_to_anyaudio(app);
        return;
    }
    let form = Form::new(app, "Sign in to AudioPub");
    let email = form.text("Email address", TextCtrlStyle::Default);
    let password = form.text("Password", TextCtrlStyle::Password);
    let confirmed = form.run(app, "Sign in", &email);
    let (email, password) = (email.get_value().trim().to_string(), password.get_value());
    form.dialog.destroy();
    if !confirmed || email.is_empty() {
        return;
    }
    app.notify("Signing in");
    background(
        app,
        move |api| api.login(&email, &password),
        |app, result| match result {
            Ok((token, user)) => {
                app.cfg.borrow().set_token(Some(&token));
                app.set_user(user);
                app.notify("Signed in");
                app.reload_everything();
            }
            Err(error) => message(app, "Sign in", &error),
        },
    );
}

/// Signs in to AnyAudio: through the browser when this copy of Pubseed can,
/// or with a personal API key.
fn sign_in_to_anyaudio(app: &Rc<App>) {
    if !crate::anyaudio::browser_sign_in_available() {
        sign_in_with_key(app);
        return;
    }
    let form = Form::new(app, "Sign in to AnyAudio");
    form.label(
        "Sign in on AnyAudio's website, in your browser, or with an API key you made there.",
    );
    let row = BoxSizer::builder(Orientation::Horizontal).build();
    let button = |label: &str, id| {
        let button = Button::builder(&form.panel)
            .with_label(label)
            .with_id(id)
            .build();
        row.add(&button, 0, SizerFlag::All, 8);
        button
    };
    let browser = button("Sign in with my &browser", ID_YES);
    let key = button("Use an API &key", ID_NO);
    button("Cancel", ID_CANCEL);
    let dialog = form.dialog;
    browser.on_click(move |_| dialog.end_modal(ID_YES));
    key.on_click(move |_| dialog.end_modal(ID_NO));
    browser.set_default();
    form.sizer.add_sizer(&row, 0, SizerFlag::AlignRight, 0);
    form.panel.set_sizer(form.sizer, true);
    let outer = BoxSizer::builder(Orientation::Vertical).build();
    outer.add(&form.panel, 1, SizerFlag::Expand, 0);
    dialog.set_sizer_and_fit(outer, true);
    browser.set_focus();
    let chosen = app.modal(|| dialog.show_modal());
    dialog.destroy();
    match chosen {
        ID_YES => sign_in_with_browser(app),
        ID_NO => sign_in_with_key(app),
        _ => {}
    }
}

fn sign_in_with_browser(app: &Rc<App>) {
    let api = app.api();
    let Api::AnyAudio(client) = &*api else { return };
    let pending = match client.start_browser_sign_in() {
        Ok(pending) => pending,
        Err(error) => return message(app, "Sign in", &error),
    };
    if !wxdragon::utils::launch_default_browser(
        &pending.url,
        wxdragon::utils::BrowserLaunchFlags::Default,
    ) {
        return message(app, "Sign in", "Couldn't open your browser");
    }
    app.notify("AnyAudio is open in your browser. Choose Allow there, then come back to Pubseed.");
    background(
        app,
        move |api| match api {
            Api::AnyAudio(client) => client.finish_browser_sign_in(pending),
            Api::AudioPub(_) => Err(String::new()),
        },
        signed_in_to_anyaudio,
    );
}

fn sign_in_with_key(app: &Rc<App>) {
    let form = Form::new(app, "Sign in to AnyAudio");
    form.label(
        "Make an API key on AnyAudio, under Settings, API, then paste it here. \
         Pubseed keeps it in Windows Credential Manager.",
    );
    let key = form.text("API key", TextCtrlStyle::Default);
    let confirmed = form.run(app, "Sign in", &key);
    let key = key.get_value().trim().to_string();
    form.dialog.destroy();
    if !confirmed || key.is_empty() {
        return;
    }
    app.notify("Signing in");
    background(
        app,
        move |api| match api {
            Api::AnyAudio(client) => client.sign_in_with_key(&key),
            Api::AudioPub(_) => Err(String::new()),
        },
        signed_in_to_anyaudio,
    );
}

/// The end of signing in to AnyAudio, which saves the sign-in itself.
fn signed_in_to_anyaudio(app: &Rc<App>, result: crate::api::Result<User>) {
    // Ignored if the user has moved to AudioPub in the meantime.
    if app.api().network() != Network::AnyAudio {
        return;
    }
    match result {
        Ok(user) => {
            app.set_user(Some(user));
            app.notify("Signed in");
            app.reload_everything();
        }
        Err(error) => message(app, "Sign in", &error),
    }
}

pub fn settings(app: &Rc<App>) {
    let cfg = app.cfg.borrow().clone();
    let form = Form::new(app, "Settings");
    let names = |items: &[&str]| {
        items
            .iter()
            .map(|item| item.to_string())
            .collect::<Vec<_>>()
    };

    let appearance = form.choice(
        "Appearance (changes when Pubseed restarts)",
        names(&["Same as Windows", "Light", "Dark"]),
        cfg.appearance as usize,
    );
    let skip = form.choice(
        "Skip back and forward by",
        SKIP_CHOICES
            .iter()
            .map(|seconds| format!("{seconds} seconds"))
            .collect(),
        SKIP_CHOICES
            .iter()
            .position(|seconds| *seconds == cfg.skip_seconds)
            .unwrap_or(1),
    );
    let close_action = form.choice(
        "When I close the window",
        names(&["Ask me", "Keep Pubseed running", "Exit Pubseed"]),
        cfg.close_action as usize,
    );
    let read_chat = CheckBox::builder(&form.panel)
        .with_label("Read live chat messages aloud")
        .build();
    read_chat.set_value(cfg.read_chat);
    form.sizer.add(&read_chat, 0, SizerFlag::All, 8);
    let announce_notifications = CheckBox::builder(&form.panel)
        .with_label("Announce new notifications")
        .build();
    announce_notifications.set_value(cfg.announce_notifications);
    form.sizer.add(&announce_notifications, 0, SizerFlag::All, 8);
    let check_updates = CheckBox::builder(&form.panel)
        .with_label("Check for updates when Pubseed starts")
        .build();
    check_updates.set_value(cfg.check_for_updates);
    form.sizer.add(&check_updates, 0, SizerFlag::All, 8);
    let outputs = || names(&["Your screen reader", "An installed voice"]);
    let announce_with = form.choice(
        "Read announcements with",
        outputs(),
        cfg.announce_with as usize,
    );
    let output = form.choice("Read chat with", outputs(), cfg.speech_output as usize);
    let installed = speech::voices();
    let mut voice_names = vec!["Windows default voice".to_string()];
    voice_names.extend(installed.iter().cloned());
    // A list filled in one call. A Choice re-measures every item each time
    // one is added, which took many seconds with hundreds of voices installed.
    form.label("Voice");
    let voice = ListBox::builder(&form.panel)
        .with_size(Size::new(340, 120))
        .build();
    acc::native_list(&voice);
    voice.set_items(&voice_names.iter().map(String::as_str).collect::<Vec<_>>());
    let current = installed.iter().position(|name| *name == cfg.voice);
    voice.set_selection(current.map_or(0, |index| index as u32 + 1), true);
    form.sizer
        .add(&voice, 0, SizerFlag::Expand | SizerFlag::All, 8);
    form.label("Voice speed");
    let rate = Slider::builder(&form.panel)
        .with_min_value(-10)
        .with_max_value(10)
        .with_value(cfg.voice_rate)
        .build();
    form.add(&rate, "Voice speed");
    let chosen_voice = move |voice: &ListBox| match voice.get_selection() {
        Some(index) if index > 0 => installed
            .get(index as usize - 1)
            .cloned()
            .unwrap_or_default(),
        _ => String::new(),
    };
    let test = Button::builder(&form.panel)
        .with_label("Test the voice")
        .build();
    form.sizer.add(&test, 0, SizerFlag::All, 8);
    {
        let chosen_voice = chosen_voice.clone();
        test.on_click(move |_| {
            speech::say(
                &chosen_voice(&voice),
                rate.value(),
                "This is how the voice will sound.",
                true,
            );
        });
    }

    // Sounds, laid out as Ramblio's are: Space turns the selected one on or
    // off, and Enter plays it.
    form.label("Sounds volume");
    let sounds_volume = Slider::builder(&form.panel)
        .with_min_value(0)
        .with_max_value(100)
        .with_value(cfg.sounds_volume as i32)
        .build();
    form.add(&sounds_volume, "Sounds volume");
    form.label("Sounds. Space turns one on or off, Enter plays it");
    let sound_list = ListBox::builder(&form.panel)
        .with_size(Size::new(340, 150))
        .build();
    acc::native_list(&sound_list);
    let sounds_on: Rc<RefCell<Vec<bool>>> =
        Rc::new(RefCell::new(SOUNDS.iter().map(|sound| cfg.sound_on(sound)).collect()));
    let row = |index: usize, on: bool| {
        format!("{}, {}", SOUNDS[index].label, if on { "on" } else { "off" })
    };
    let rows: Vec<String> = sounds_on
        .borrow()
        .iter()
        .enumerate()
        .map(|(index, on)| row(index, *on))
        .collect();
    sound_list.set_items(&rows.iter().map(String::as_str).collect::<Vec<_>>());
    sound_list.set_selection(0, true);
    form.sizer
        .add(&sound_list, 0, SizerFlag::Expand | SizerFlag::All, 8);
    let play_sound = Button::builder(&form.panel)
        .with_label("Play the sound")
        .build();
    form.sizer.add(&play_sound, 0, SizerFlag::All, 8);
    let play = move || {
        if let Some(index) = sound_list.get_selection() {
            crate::sounds::play(SOUNDS[index as usize].name, sounds_volume.value() as u32);
        }
    };
    play_sound.on_click(move |_| play());
    {
        let sounds_on = sounds_on.clone();
        form.dialog.on_char_hook(move |event| {
            let mut used = false;
            if let WindowEventData::Keyboard(key) = &event
                && sound_list.has_focus()
                && !key.control_down()
                && !key.alt_down()
                && let Some(index) = sound_list.get_selection()
            {
                let index = index as usize;
                match key.get_key_code().unwrap_or(0) {
                    WXK_SPACE => {
                        let on = {
                            let mut sounds_on = sounds_on.borrow_mut();
                            sounds_on[index] = !sounds_on[index];
                            sounds_on[index]
                        };
                        // Rewriting the row has the screen reader read it again.
                        sound_list.set_string(index as u32, &row(index, on));
                        used = true;
                    }
                    WXK_RETURN | WXK_NUMPAD_ENTER => {
                        play();
                        used = true;
                    }
                    _ => {}
                }
            }
            event.skip(!used);
        });
    }

    let confirmed = form.run(app, "OK", &appearance);
    if confirmed {
        let mut cfg = app.cfg.borrow_mut();
        cfg.appearance = [Appearance::System, Appearance::Light, Appearance::Dark]
            [appearance.get_selection().unwrap_or(0).min(2) as usize];
        cfg.skip_seconds = SKIP_CHOICES[skip.get_selection().unwrap_or(1).min(3) as usize];
        cfg.close_action = [CloseAction::Ask, CloseAction::KeepRunning, CloseAction::Exit]
            [close_action.get_selection().unwrap_or(0).min(2) as usize];
        cfg.read_chat = read_chat.get_value();
        cfg.announce_notifications = announce_notifications.get_value();
        cfg.check_for_updates = check_updates.get_value();
        let chosen = |choice: &Choice| match choice.get_selection() {
            Some(1) => SpeechOutput::Voice,
            _ => SpeechOutput::ScreenReader,
        };
        cfg.announce_with = chosen(&announce_with);
        cfg.speech_output = chosen(&output);
        cfg.voice = chosen_voice(&voice);
        cfg.voice_rate = rate.value();
        cfg.sounds_volume = sounds_volume.value() as u32;
        // Only sounds changed from how they start are written down.
        cfg.sounds = SOUNDS
            .iter()
            .zip(sounds_on.borrow().iter())
            .filter(|(sound, on)| sound.on_by_default != **on)
            .map(|(sound, on)| (sound.name.to_string(), *on))
            .collect();
        cfg.save();
        if let Some(menu_bar) = app.w.frame.get_menu_bar() {
            menu_bar.check_item(ID_READ_CHAT, cfg.read_chat);
            for (id, direction) in [(ID_SKIP_BACK, -1), (ID_SKIP_FORWARD, 1)] {
                if let Some(item) = menu_bar.find_item(id) {
                    item.set_label(&playback::skip_label(direction, cfg.skip_seconds));
                }
            }
        }
    }
    form.dialog.destroy();
}
