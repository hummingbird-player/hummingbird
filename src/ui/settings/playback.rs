use cntp_i18n::tr;
use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, App, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    Render, Rgba, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::{
    devices::{builtin::CONTROLLED_DEVICE_PROVIDER, format::SampleFormat},
    playback::{events::OutputDeviceList, interface::PlaybackInterface},
    power::PowerManager,
    settings::{Settings, SettingsGlobal, playback::OutputDeviceSetting, save_settings},
    ui::{
        components::{
            callout::callout, checkbox::checkbox, dropdown::dropdown, icons::ALERT_CIRCLE,
            label::label, labeled_slider::labeled_slider, section_header::section_header,
            tooltip::build_tooltip,
        },
        controls::output_details::{depth_label, rate_label},
        models::PlaybackInfo,
        theme::Theme,
    },
};

pub struct PlaybackSettings {
    settings: Entity<Settings>,
    output_devices: Entity<Option<OutputDeviceList>>,
}

/// The device list and formats that apply to the current settings: `formats` is `None` unless the
/// list describes the selected device in the selected mode.
struct OutputChoices {
    devices: Vec<(Option<OutputDeviceSetting>, SharedString)>,
    formats: Option<Vec<(SampleFormat, u32)>>,
}

impl OutputChoices {
    fn new(
        list: Option<&OutputDeviceList>,
        playback: &crate::settings::playback::PlaybackSettings,
    ) -> Self {
        let exclusive = playback.exclusive_active();
        let list = list.filter(|list| list.exclusive == exclusive);

        let mut devices: Vec<(Option<OutputDeviceSetting>, SharedString)> = vec![(
            None,
            tr!("PLAYBACK_OUTPUT_DEVICE_DEFAULT", "System default").into(),
        )];
        if let Some(list) = list {
            devices.extend(list.devices.iter().map(|device| {
                (
                    Some(OutputDeviceSetting {
                        uid: device.uid.clone(),
                        name: device.name.clone(),
                    }),
                    device.name.clone().into(),
                )
            }));
        }
        // keep a disconnected device selectable, so choosing it again isn't required
        if let Some(selected) = &playback.output_device
            && !devices
                .iter()
                .any(|(d, _)| d.as_ref().is_some_and(|d| d.uid == selected.uid))
        {
            let label = if list.is_some() {
                tr!(
                    "PLAYBACK_OUTPUT_DEVICE_DISCONNECTED",
                    "{{name}} (Disconnected)",
                    name = selected.name.clone()
                )
                .into()
            } else {
                selected.name.clone().into()
            };
            devices.push((Some(selected.clone()), label));
        }

        let selected_uid = playback.output_device.as_ref().map(|d| d.uid.as_str());
        let formats = list
            .and_then(|list| list.formats.as_ref())
            .filter(|formats| formats.device.as_deref() == selected_uid)
            .map(|formats| formats.pairs.clone());

        Self { devices, formats }
    }

    /// Sample formats the device supports at `rate`, or at any rate when it's automatic.
    fn sample_formats(&self, rate: Option<u32>) -> Vec<SampleFormat> {
        let mut formats: Vec<SampleFormat> = self
            .formats
            .iter()
            .flatten()
            .filter(|(_, r)| rate.is_none_or(|rate| rate == *r))
            .map(|(format, _)| *format)
            .collect();
        formats.sort_by_key(|format| (format.bits(), format.is_float()));
        formats.dedup();
        formats
    }

    /// Rates the device supports with `format`, or with any format when it's automatic.
    fn sample_rates(&self, format: Option<SampleFormat>) -> Vec<u32> {
        let mut rates: Vec<u32> = self
            .formats
            .iter()
            .flatten()
            .filter(|(f, _)| format.is_none_or(|format| format == *f))
            .map(|(_, rate)| *rate)
            .collect();
        rates.sort_unstable();
        rates.dedup();
        rates
    }
}

impl PlaybackSettings {
    pub fn new(cx: &mut App) -> Entity<Self> {
        cx.new(|cx| {
            let settings = cx.global::<SettingsGlobal>().model.clone();
            let output_devices = cx.global::<PlaybackInfo>().output_devices.clone();
            cx.observe(&settings, |_, _, cx| cx.notify()).detach();
            cx.observe(&output_devices, |this: &mut Self, _, cx| {
                this.drop_unsupported_format(cx);
                cx.notify();
            })
            .detach();

            cx.global::<PlaybackInterface>().list_output_devices();

            Self {
                settings,
                output_devices,
            }
        })
    }

    /// Resets the sample format and rate to automatic if the device no longer supports them,
    /// e.g. because it was swapped for another with the same UID.
    fn drop_unsupported_format(&self, cx: &mut App) {
        let playback = self.settings.read(cx).playback.clone();
        let choices = OutputChoices::new(self.output_devices.read(cx).as_ref(), &playback);
        if choices.formats.is_none() {
            return;
        }
        let format_ok = playback.output_sample_format.is_none_or(|format| {
            choices
                .sample_formats(playback.output_sample_rate)
                .contains(&format)
        });
        let rate_ok = playback
            .output_sample_rate
            .is_none_or(|rate| choices.sample_rates(None).contains(&rate));
        if format_ok && rate_ok {
            return;
        }
        self.update_playback(cx, move |playback| {
            // a format is only offered alongside the rate, so a bad rate invalidates both
            if !rate_ok {
                playback.output_sample_rate = None;
            }
            playback.output_sample_format = None;
        });
    }

    /// Applies a change to the output and asks for the devices and formats it makes available.
    fn update_output(
        &self,
        cx: &mut App,
        update: impl FnOnce(&mut crate::settings::playback::PlaybackSettings),
    ) {
        self.update_playback(cx, update);
        cx.global::<PlaybackInterface>().list_output_devices();
    }

    /// The bit depth and sample rate dropdowns, offering what `choices` says the device supports.
    fn format_controls(
        &self,
        playback: &crate::settings::playback::PlaybackSettings,
        choices: &OutputChoices,
        cx: &mut Context<Self>,
    ) -> (AnyElement, AnyElement) {
        let automatic: SharedString = tr!("PLAYBACK_OUTPUT_AUTOMATIC", "Automatic").into();

        // each list only offers what the device supports alongside the other choice, so every
        // combination presented can be opened
        let mut sample_formats = choices.sample_formats(playback.output_sample_rate);
        let mut sample_rates = choices.sample_rates(playback.output_sample_format);
        // until the device's formats arrive, show the stored choice rather than hiding it
        if choices.formats.is_none() {
            sample_formats.extend(playback.output_sample_format);
            sample_rates.extend(playback.output_sample_rate);
        }

        let format_dropdown = sample_formats
            .into_iter()
            .fold(
                dropdown::<Option<SampleFormat>>("playback-output-bit-depth")
                    .full_width()
                    .selected(playback.output_sample_format)
                    .option(None, automatic.clone()),
                |dropdown, format| dropdown.option(Some(format), depth_label(format)),
            )
            .on_change(
                cx.listener(|this: &mut Self, format: &Option<SampleFormat>, _, cx| {
                    let format = *format;
                    this.update_playback(cx, move |playback| {
                        playback.output_sample_format = format;
                    });
                }),
            );

        let rate_dropdown = sample_rates
            .into_iter()
            .fold(
                dropdown::<Option<u32>>("playback-output-sample-rate")
                    .full_width()
                    .selected(playback.output_sample_rate)
                    .option(None, automatic),
                |dropdown, rate| dropdown.option(Some(rate), rate_label(rate)),
            )
            .on_change(cx.listener(|this: &mut Self, rate: &Option<u32>, _, cx| {
                let rate = *rate;
                this.update_playback(cx, move |playback| {
                    playback.output_sample_rate = rate;
                });
            }));

        (
            format_dropdown.into_any_element(),
            rate_dropdown.into_any_element(),
        )
    }

    /// The "Exclusive" checkbox beside the device dropdown.
    fn exclusive_toggle(
        playback: &crate::settings::playback::PlaybackSettings,
        text_color: Rgba,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id("playback-exclusive")
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(6.0))
            .cursor_pointer()
            .tooltip(build_tooltip(tr!(
                "PLAYBACK_EXCLUSIVE_TOOLTIP",
                "When checked, Hummingbird takes control of the audio device from the operating \
                 system, allowing bit-perfect playback when possible."
            )))
            .on_click(cx.listener(|this, _, _, cx| {
                // UIDs and formats differ between providers
                this.update_output(cx, |playback| {
                    playback.exclusive = !playback.exclusive;
                    playback.output_device = None;
                    playback.output_sample_format = None;
                    playback.output_sample_rate = None;
                });
            }))
            .child(checkbox("playback-exclusive-check", playback.exclusive))
            .child(
                div()
                    .text_size(px(15.0))
                    .text_color(text_color)
                    .child(tr!("PLAYBACK_EXCLUSIVE", "Exclusive")),
            )
    }

    fn render_output(
        &self,
        playback: &crate::settings::playback::PlaybackSettings,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let text_color = cx.global::<Theme>().text;
        let choices = OutputChoices::new(self.output_devices.read(cx).as_ref(), playback);

        let heading = |text: SharedString| {
            div()
                .text_size(px(15.0))
                .overflow_hidden()
                .text_ellipsis()
                .child(text)
        };

        let selected_uid = playback.output_device.as_ref().map(|d| d.uid.clone());
        let device_dropdown = choices.devices.iter().fold(
            dropdown::<Option<String>>("playback-output-device")
                .full_width()
                .selected(selected_uid)
                // devices may have been connected or disconnected since the list was fetched
                .on_open(|_, cx| cx.global::<PlaybackInterface>().list_output_devices()),
            |dropdown, (value, label)| {
                dropdown.option(value.as_ref().map(|d| d.uid.clone()), label.clone())
            },
        );
        let device_dropdown = device_dropdown.on_change(cx.listener(
            |this: &mut Self, uid: &Option<String>, _, cx| {
                let current_uid = this
                    .settings
                    .read(cx)
                    .playback
                    .output_device
                    .as_ref()
                    .map(|d| d.uid.as_str());
                if current_uid == uid.as_deref() {
                    return;
                }
                let device = match uid {
                    None => None,
                    Some(uid) => {
                        let Some(info) = this
                            .output_devices
                            .read(cx)
                            .as_ref()
                            .and_then(|list| list.devices.iter().find(|d| &d.uid == uid))
                        else {
                            return;
                        };
                        Some(OutputDeviceSetting {
                            uid: info.uid.clone(),
                            name: info.name.clone(),
                        })
                    }
                };
                // what the old device supported says nothing about the new one
                this.update_output(cx, move |playback| {
                    playback.output_device = device;
                    playback.output_sample_format = None;
                    playback.output_sample_rate = None;
                });
            },
        ));

        // exclusive mode always matches the source, which bit-perfect playback depends on
        let exclusive = playback.exclusive_active();
        let locked = |id: &'static str| {
            div()
                .id(id)
                .w_full()
                .tooltip(build_tooltip(tr!(
                    "PLAYBACK_OUTPUT_FORMAT_LOCKED_TOOLTIP",
                    "While in exclusive mode, Hummingbird automatically matches your device's \
                     settings to the music you're playing. This is necessary for consistent \
                     bit-perfect playback and cannot be changed. If you're having issues, report \
                     a bug or turn off exclusive mode."
                )))
                .child(
                    dropdown::<Option<()>>(SharedString::from(format!("{id}-dropdown")))
                        .full_width()
                        .disabled(true)
                        .selected(None)
                        .option(
                            None,
                            tr!("PLAYBACK_OUTPUT_MATCHES_SOURCE", "Automatically matched"),
                        ),
                )
                .into_any_element()
        };
        let (format_control, rate_control) = if exclusive {
            (
                locked("playback-output-bit-depth-locked"),
                locked("playback-output-sample-rate-locked"),
            )
        } else {
            self.format_controls(playback, &choices, cx)
        };

        let column = |label: SharedString, control: AnyElement| {
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .flex_1()
                .min_w_0()
                .child(heading(label))
                .child(control)
        };

        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .w_full()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .w_full()
                    .child(heading(
                        tr!("PLAYBACK_OUTPUT_DEVICE", "Output device").into(),
                    ))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(12.0))
                            .w_full()
                            .child(div().flex_1().min_w_0().child(device_dropdown))
                            .when(CONTROLLED_DEVICE_PROVIDER.is_some(), |this| {
                                this.child(Self::exclusive_toggle(playback, text_color, cx))
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap(px(12.0))
                    .w_full()
                    .child(column(
                        tr!("PLAYBACK_OUTPUT_BIT_DEPTH", "Bit depth").into(),
                        format_control,
                    ))
                    .child(column(
                        tr!("PLAYBACK_OUTPUT_SAMPLE_RATE", "Sample rate").into(),
                        rate_control,
                    )),
            )
    }

    fn update_playback(
        &self,
        cx: &mut App,
        update: impl FnOnce(&mut crate::settings::playback::PlaybackSettings),
    ) {
        self.settings.update(cx, move |settings, cx| {
            update(&mut settings.playback);

            save_settings(cx, settings);
            cx.notify();
        });
    }
}

impl Render for PlaybackSettings {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let playback = self.settings.read(cx).playback.clone();
        let exclusive = playback.exclusive_active();

        div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(section_header(tr!("PLAYBACK")))
            // the sound server has to set the card up again after it's given back
            .when(cfg!(target_os = "linux") && exclusive, |this| {
                this.child(
                    callout(tr!(
                        "PLAYBACK_BIT_PERFECT_LINUX_DELAY",
                        "Switching tracks and resuming playback may result in a slight delay, \
                             which is required to ensure your operating system's audio services \
                             recognize the device properly."
                    ))
                    .icon(ALERT_CIRCLE),
                )
            })
            .child(self.render_output(&playback, cx))
            .child(
                label(
                    "playback-always-repeat",
                    tr!("PLAYBACK_ALWAYS_REPEAT", "Always repeat"),
                )
                .subtext(tr!(
                    "PLAYBACK_ALWAYS_REPEAT_SUBTEXT",
                    "Disables the \"Off\" repeat mode."
                ))
                .cursor_pointer()
                .w_full()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.update_playback(cx, |playback| {
                        playback.always_repeat = !playback.always_repeat;
                    });
                }))
                .child(checkbox(
                    "playback-always-repeat-check",
                    playback.always_repeat,
                )),
            )
            .child(
                label(
                    "playback-prev-track-jump-first",
                    tr!(
                        "PLAYBACK_PREVIOUS_JUMPS",
                        "Previous button jumps to the beginning of the track if \
                        more than 5 seconds has elapsed"
                    ),
                )
                .cursor_pointer()
                .w_full()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.update_playback(cx, |playback| {
                        playback.prev_track_jump_first = !playback.prev_track_jump_first;
                    });
                }))
                .child(checkbox(
                    "playback-prev-track-jump-first-check",
                    playback.prev_track_jump_first,
                )),
            )
            .child(
                label(
                    "playback-keep-current-on-clear",
                    tr!(
                        "PLAYBACK_KEEP_CURRENT_ON_CLEAR",
                        "Keep current track when clearing queue"
                    ),
                )
                .subtext(tr!(
                    "PLAYBACK_KEEP_CURRENT_ON_CLEAR_SUBTEXT",
                    "Preserves the currently playing song instead of removing all tracks."
                ))
                .cursor_pointer()
                .w_full()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.update_playback(cx, |playback| {
                        playback.keep_current_on_queue_clear =
                            !playback.keep_current_on_queue_clear;
                    });
                }))
                .child(checkbox(
                    "playback-keep-current-on-clear-check",
                    playback.keep_current_on_queue_clear,
                )),
            )
            .child(
                label("playback-consume", tr!("PLAYBACK_CONSUME", "Consume mode"))
                    .subtext(tr!(
                        "PLAYBACK_CONSUME_SUBTEXT",
                        "Removes songs from the queue after they finish playing."
                    ))
                    .cursor_pointer()
                    .w_full()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.update_playback(cx, |playback| {
                            playback.consume = !playback.consume;
                        });
                    }))
                    .child(checkbox("playback-consume-check", playback.consume)),
            )
            .when(
                !cfg!(target_os = "windows") && playback.output_sample_rate.is_none() && !exclusive,
                |this| {
                    this.child(
                        label(
                            "playback-only-resample-when-necessary",
                            tr!(
                                "PLAYBACK_ONLY_RESAMPLE_WHEN_NECESSARY",
                                "Only resample when necessary"
                            ),
                        )
                        .subtext(tr!(
                            "PLAYBACK_ONLY_RESAMPLE_WHEN_NECESSARY_SUBTEXT",
                            "Sends the audio directly to your operating system without resampling. \
                        Your operating system may resample the audio if it does not support the \
                        output sample rate."
                        ))
                        .cursor_pointer()
                        .w_full()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.update_playback(cx, |playback| {
                                playback.only_resample_when_necessary =
                                    !playback.only_resample_when_necessary;
                            });
                        }))
                        .child(checkbox(
                            "playback-only-resample-when-necessary-check",
                            playback.only_resample_when_necessary,
                        )),
                    )
                },
            )
            .child({
                let settings = self.settings.clone();
                label(
                    "playback-rg-fallback-preamp",
                    tr!("PLAYBACK_RG_FALLBACK_PREAMP", "ReplayGain fallback pre-amp"),
                )
                .subtext(tr!(
                    "PLAYBACK_RG_FALLBACK_PREAMP_SUBTEXT",
                    "Applied when tracks have no ReplayGain data."
                ))
                .w_full()
                .child(
                    labeled_slider("rg-fallback-preamp")
                        .slider_id("rg-fallback-preamp-track")
                        .w(px(250.0))
                        .min(-6.0)
                        .max(6.0)
                        .value(playback.replaygain.fallback_preamp_db as f32)
                        .default_value(0.0)
                        .format_value(|v| -> SharedString { format!("{:+.1} dB", v).into() })
                        .on_change(move |v, _, cx| {
                            settings.update(cx, |settings, cx| {
                                settings.playback.replaygain.fallback_preamp_db = v as f64;
                                save_settings(cx, settings);
                                cx.notify();
                            });
                        }),
                )
            })
            .child(
                label(
                    "playback-prevent-idle",
                    tr!("PLAYBACK_PREVENT_IDLE", "Prevent system idle when playing"),
                )
                .subtext(tr!(
                    "PLAYBACK_PREVENT_IDLE_SUBTEXT",
                    "Stops the screensaver and system sleep during playback."
                ))
                .cursor_pointer()
                .w_full()
                .on_click(cx.listener(move |this, _, _, cx| {
                    let prevent_idle = !this.settings.read(cx).playback.prevent_idle;
                    this.update_playback(cx, |playback| {
                        playback.prevent_idle = prevent_idle;
                    });
                    let power = cx.global::<PowerManager>().clone();
                    power.set_prevent_idle(cx, prevent_idle);
                }))
                .child(checkbox(
                    "playback-prevent-idle-check",
                    playback.prevent_idle,
                )),
            )
    }
}
