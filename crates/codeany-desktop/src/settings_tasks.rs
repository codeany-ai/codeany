//! Settings → Scheduled tasks: every task of this device, and the editor a
//! task is made or changed in. A thread's own tasks are also listed in its
//! overview (`crate::workspace`), which opens this editor.

use super::*;
use crate::tasks::{
    IntervalUnit, MIN_INTERVAL_SECS, Missed, RunContext, RunStatus, Schedule, ScheduledTask, Shape, Target, WEEKDAYS,
    interval_parts, parse_local, parse_time,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Daily,
    Interval,
    Once,
    /// A cron expression typed as it is.
    Cron,
}

impl Kind {
    const ALL: [Kind; 4] = [Kind::Daily, Kind::Interval, Kind::Once, Kind::Cron];

    fn label(self) -> &'static str {
        match self {
            Kind::Daily => "At a time of day",
            Kind::Interval => "On an interval",
            Kind::Once => "Once",
            Kind::Cron => "Cron expression",
        }
    }
}

/// The task being made or changed, with its inputs.
pub(super) struct TaskEditor {
    /// The task as saved, or the new one before it is.
    task: ScheduledTask,
    is_new: bool,
    title: Entity<InputState>,
    prompt: Entity<TextareaState>,
    kind: Kind,
    /// `HH:MM`, for a time of day and for a one-time run.
    time: Entity<InputState>,
    weekdays: Vec<u32>,
    every: Entity<InputState>,
    unit: IntervalUnit,
    /// `YYYY-MM-DD`, for a one-time run.
    date: Entity<InputState>,
    /// Five cron fields, read in the task's time zone.
    cron: Entity<InputState>,
    target: Target,
    /// Each run starts afresh there: a new session of the thread, a new
    /// topic of the bot's chat.
    fresh: bool,
    /// The thread offered to continue: the one the task is bound to, or the
    /// one open when the editor was.
    thread: Option<(u64, String)>,
    context: RunContext,
    error: Option<String>,
}

impl Settings {
    pub(crate) fn show_tasks(&mut self, cx: &mut Context<Self>) {
        self.select_section(Section::Tasks, cx);
    }

    pub(crate) fn show_tasks_for(&mut self, device: Option<String>, cx: &mut Context<Self>) {
        self.task_device = device;
        self.select_section(Section::Tasks, cx);
    }

    /// Start a task: one that continues `thread`, or one that starts a
    /// thread each run with the composer's current choices.
    pub(crate) fn new_task(&mut self, thread: Option<u64>, window: &mut Window, cx: &mut Context<Self>) {
        self.select_section(Section::Tasks, cx);
        let Some(panel) = self.agent_panel.upgrade() else { return };
        let Some(context) = panel.read(cx).task_context_for_device(thread, self.task_device.as_deref()) else {
            self.task_error = Some(t("Pick an agent in the composer first.").into());
            cx.notify();
            return;
        };
        if self.task_device != context.machine {
            self.task_device = context.machine.clone();
        }
        // Made in a bot's or a group's chat, it talks to the bot or the group.
        let target = thread.map_or(Target::NewThread, |id| panel.read(cx).task_target_for(id));
        let task = ScheduledTask::new(
            String::new(),
            String::new(),
            Schedule::daily(9, 0, &[]),
            target,
            context,
        );
        self.open_task_editor(task, true, window, cx);
    }

    pub(crate) fn edit_task(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.select_section(Section::Tasks, cx);
        let task = self.agent_panel.upgrade().and_then(|panel| panel.read(cx).tasks().into_iter().find(|task| task.id == id));
        if let Some(task) = task {
            if self.task_device != task.context.machine {
                self.task_device = task.context.machine.clone();
            }
            self.open_task_editor(task, false, window, cx);
        }
    }

    fn open_task_editor(&mut self, task: ScheduledTask, is_new: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = self.agent_panel.upgrade() else { return };
        let thread = {
            let panel = panel.read(cx);
            let id = match task.target {
                Target::Thread(id) => Some(id),
                // The thread open, unless it is a bot's or a group's chat or
                // belongs to a different device.
                Target::NewThread => panel
                    .thread_tasks()
                    .map(|(id, _)| id)
                    .filter(|id| {
                        matches!(panel.task_target_for(*id), Target::Thread(_))
                            && panel.thread_machine(*id) == task.context.machine
                    }),
                Target::Bot(_) | Target::Group(_) => None,
            };
            id.and_then(|id| panel.thread_title(id).map(|title| (id, title)))
        };
        let tomorrow = chrono::Local::now() + chrono::Duration::days(1);
        let (kind, time, weekdays, every, unit, date) = match task.schedule.shape() {
            Shape::Daily { hour, minute, weekdays } => {
                (Kind::Daily, format!("{hour:02}:{minute:02}"), weekdays, 2, IntervalUnit::Hours, tomorrow)
            }
            Shape::Interval { every_secs } => {
                let (n, unit) = interval_parts(every_secs);
                (Kind::Interval, "09:00".into(), Vec::new(), n, unit, tomorrow)
            }
            Shape::Once { at } => {
                use chrono::TimeZone as _;
                let at = chrono::Local.timestamp_opt(at, 0).single().unwrap_or(tomorrow);
                (Kind::Once, at.format("%H:%M").to_string(), Vec::new(), 2, IntervalUnit::Hours, at)
            }
            Shape::Cron => (Kind::Cron, "09:00".into(), Vec::new(), 2, IntervalUnit::Hours, tomorrow),
        };
        let cron = match task.schedule.kind {
            crate::tasks::Kind::Cron => task.schedule.expr.clone(),
            _ => "0 9 * * 1-5".into(),
        };
        let input = |value: String, placeholder: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| {
                let mut input = InputState::new(window, cx).placeholder(placeholder);
                input.set_value(value, window, cx);
                input
            })
        };
        let title = input(task.title.clone(), "", window, cx);
        let prompt = cx.new(|cx| {
            let mut input = TextareaState::new(window, cx).auto_grow(4, 12).placeholder(t("What the agent should do each run"));
            input.set_value(task.prompt.clone(), window, cx);
            input
        });
        let time = input(time, "09:00", window, cx);
        let every = input(every.to_string(), "2", window, cx);
        let date = input(date.format("%Y-%m-%d").to_string(), "2026-12-01", window, cx);
        let cron = input(cron, "0 9 * * 1-5", window, cx);
        title.update(cx, |input, cx| input.focus(window, cx));
        self.task_error = None;
        self.task_delete = None;
        self.task_editor = Some(TaskEditor {
            target: task.target.clone(),
            fresh: task.fresh,
            context: task.context.clone(),
            task,
            is_new,
            title,
            prompt,
            kind,
            time,
            weekdays,
            every,
            unit,
            date,
            cron,
            thread,
            error: None,
        });
        cx.notify();
    }

    /// The schedule the editor's inputs spell, or what is wrong with them.
    fn task_schedule(editor: &TaskEditor, cx: &App) -> Result<Schedule, &'static str> {
        let time = editor.time.read(cx).value();
        match editor.kind {
            Kind::Daily => {
                let (hour, minute) = parse_time(&time).ok_or("Enter a time like 09:30.")?;
                Ok(Schedule::daily(hour, minute, &editor.weekdays))
            }
            Kind::Interval => {
                let every = editor.every.read(cx).value().trim().parse::<u64>().ok().filter(|n| *n > 0);
                let every_secs = every.ok_or("Enter how often as a whole number.")?.saturating_mul(editor.unit.secs());
                if every_secs < MIN_INTERVAL_SECS {
                    return Err("The shortest interval is 5 minutes.");
                }
                Ok(Schedule::every(every_secs))
            }
            Kind::Once => {
                let at = parse_local(&editor.date.read(cx).value(), &time)
                    .ok_or("Enter a date like 2026-12-01 and a time like 09:30.")?;
                if at <= chrono::Local::now().timestamp() {
                    return Err("Pick a time that has not passed.");
                }
                Ok(Schedule::at(at))
            }
            Kind::Cron => {
                let mut schedule = Schedule::cron(&editor.cron.read(cx).value());
                // A task from elsewhere keeps the time zone it was written for.
                if editor.task.schedule.kind == crate::tasks::Kind::Cron && !editor.task.schedule.timezone.is_empty() {
                    schedule.timezone.clone_from(&editor.task.schedule.timezone);
                }
                match schedule.problem() {
                    Some(problem) => Err(problem),
                    None => Ok(schedule),
                }
            }
        }
    }

    fn save_task(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &mut self.task_editor else { return };
        let prompt = editor.prompt.read(cx).value().trim().to_string();
        if prompt.is_empty() {
            editor.error = Some(t("Write what the agent should do.").into());
            cx.notify();
            return;
        }
        let schedule = match Self::task_schedule(editor, cx) {
            Ok(schedule) => schedule,
            Err(problem) => {
                editor.error = Some(t(problem).into());
                cx.notify();
                return;
            }
        };
        let mut title = editor.title.read(cx).value().trim().to_string();
        if title.is_empty() {
            title = prompt.lines().next().unwrap_or_default().chars().take(60).collect();
        }
        let mut task = editor.task.clone();
        // A one-time task given a new time waits for it again.
        if editor.is_new || (schedule.kind == crate::tasks::Kind::At && schedule != task.schedule) {
            task.enabled = true;
        }
        // A missed time of day is skipped; a missed one-time run or interval runs late.
        if editor.is_new || schedule.kind != task.schedule.kind {
            task.missed = Missed::default_for(&schedule);
        }
        task.title = title;
        task.prompt = prompt;
        task.schedule = schedule;
        task.target = editor.target.clone();
        // Only a thread or a bot's chat starts afresh.
        task.fresh = editor.fresh && matches!(task.target, Target::Thread(_) | Target::Bot(_));
        task.context = editor.context.clone();
        if self.task_device != task.context.machine {
            self.task_device = task.context.machine.clone();
        }
        if let Some(panel) = self.agent_panel.upgrade() {
            panel.update(cx, |panel, cx| panel.save_task(task, cx));
        }
        self.task_editor = None;
        cx.notify();
    }

    pub(super) fn render_tasks(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let panel = self.agent_panel.upgrade();
        let mut tasks = panel.as_ref().map(|panel| panel.read(cx).tasks()).unwrap_or_default();
        tasks.retain(|task| task.context.machine == self.task_device);
        let now = chrono::Local::now().timestamp();
        let editing = self.task_editor.as_ref().map(|editor| (editor.task.id.clone(), editor.is_new));
        let online = self.task_device.as_deref().is_none_or(|id| {
            self.agent_panel
                .upgrade()
                .is_some_and(|panel| panel.read(cx).machine_online(id))
        });
        let toolbar = div()
            .py_3()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(tf("{n} scheduled tasks set up", &[("n", tasks.len().to_string())])),
            )
            .child(
                Button::new("task-add")
                    .outline()
                    .app_icon(IconName::Plus)
                    .app_label(t("New task"))
                    .disabled(editing.is_some() || !online)
                    .on_click(cx.listener(|this, _, window, cx| this.new_task(None, window, cx))),
            );
        let description = self.device_description(
            self.task_device.clone(),
            "Manage the scheduled tasks on this device.",
            "Manage the scheduled tasks on {device}.",
            cx,
        );
        let mut section = div().child(self.device_heading("Scheduled tasks", DeviceFilter::Tasks, cx)).child(description).child(toolbar);
        if let Some(error) = self.task_error.clone() {
            section = section.child(Self::error_banner(error, cx));
        }
        if editing.as_ref().is_some_and(|(_, is_new)| *is_new) {
            section = section.child(self.render_task_editor(cx));
        }
        if tasks.is_empty() {
            return section
                .when(editing.is_none(), |this| {
                    this.child(
                        div()
                            .py_8()
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .child(t("No scheduled tasks yet.")),
                    )
                })
                .into_any_element();
        }
        let mut rows = div();
        for (ix, task) in tasks.into_iter().enumerate() {
            let id = task.id.clone();
            let open = editing.as_ref().is_some_and(|(editing, is_new)| !is_new && *editing == id);
            let running = task.last_status == RunStatus::Running;
            let status = task.last_status.label().map(|label| {
                let color = match task.last_status {
                    RunStatus::Succeeded => theme.success,
                    RunStatus::Failed => theme.danger,
                    RunStatus::Missed => theme.warning,
                    _ => theme.primary,
                };
                div()
                    .px(px(6.))
                    .rounded_md()
                    .bg(color.opacity(0.1))
                    .text_color(color)
                    .flex_none()
                    .child(t(label))
            });
            let problem = task
                .last_error
                .clone()
                .filter(|_| matches!(task.last_status, RunStatus::Failed | RunStatus::Missed));
            let name = self.agent_panel.upgrade().and_then(|panel| panel.read(cx).task_target_name(&task.target));
            let destination = name.map(|name| target_label(&task.target, task.fresh, &name));
            let settings = cx.entity().downgrade();
            let last_thread = task.last_thread;
            let show_run_actions = cfg!(feature = "bot-groups") || !matches!(task.target, Target::Group(_));
            let menu = Button::new(("task-menu", ix))
                .ghost()
                .app_icon(IconName::Ellipsis)
                .dropdown_menu({
                    let id = id.clone();
                    move |menu, _, _| {
                        let on = |action: fn(&mut Settings, &str, &mut Window, &mut Context<Settings>)| {
                            let settings = settings.clone();
                            let id = id.clone();
                            move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                                settings.update(cx, |this, cx| action(this, &id, window, cx)).ok();
                            }
                        };
                        menu.item(style::menu_item_with_icon(t("Edit"), IconName::Pencil).on_click(on(|this, id, window, cx| {
                            this.edit_task(id, window, cx)
                        })))
                        .when(show_run_actions, |menu| {
                            menu.item(style::menu_item_with_icon(t("Run now"), IconName::Play).disabled(running).on_click(on(
                                |this, id, _, cx| {
                                    if let Some(panel) = this.agent_panel.upgrade() {
                                        panel.update(cx, |panel, cx| panel.run_task_now(id, cx));
                                    }
                                },
                            )))
                            .item(style::menu_item_with_icon(t("Open last run"), IconName::MessageSquare)
                                .disabled(last_thread.is_none())
                                .on_click(on(|this, id, window, cx| {
                                    let Some(panel) = this.agent_panel.upgrade() else { return };
                                    let last = panel.read(cx).tasks().into_iter().find(|task| task.id == id).and_then(|task| task.last_thread);
                                    let Some(thread) = last else { return };
                                    if panel.read(cx).thread_title(thread).is_some() {
                                        window.close_dialog(cx);
                                        panel.update(cx, |panel, cx| panel.select_thread(thread, window, cx));
                                    }
                                })))
                        })
                        .separator()
                        .item(style::menu_item_with_icon(t("Delete"), IconName::Trash).on_click(on(|this, id, _, cx| {
                            this.task_delete = Some(id.to_string());
                            cx.notify();
                        })))
                    }
                });
            let device_name = task.context.machine.as_deref().map_or_else(
                || t("This device").to_owned(),
                |id| panel.as_ref().map_or_else(
                    || task.context.machine_name.as_deref().unwrap_or(id).to_owned(),
                    |panel| panel.read(cx).machine_name(id, task.context.machine_name.as_deref()),
                ),
            );
            let summary = format!("{} · {device_name}", task.summary(now));
            let mut row = div()
                .py_3()
                .flex()
                .flex_col()
                .gap_2()
                .border_b_1()
                .border_color(theme.border.opacity(0.6))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(3.))
                                .text_size(TEXT)
                                .child(
                                    div()
                                        .font_weight(FontWeight::MEDIUM)
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .child(task.title.clone()),
                                )
                                .child(
                                    div()
                                        .text_color(theme.muted_foreground)
                                        .line_clamp(2)
                                        .child(task.prompt.clone()),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .text_color(theme.muted_foreground)
                                        .child(
                                            div()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .text_ellipsis()
                                                .whitespace_nowrap()
                                                .child(match destination {
                                                    Some(destination) => format!("{summary} · {destination}"),
                                                    None => summary,
                                                }),
                                        )
                                        .children(status),
                                )
                                .when_some(problem, |this, problem| {
                                    this.child(div().text_color(theme.danger).child(problem))
                                }),
                        )
                        .child(Switch::new(("task-enabled", ix)).checked(task.enabled).on_click(cx.listener({
                            let id = id.clone();
                            move |this, on: &bool, _, cx| {
                                if let Some(panel) = this.agent_panel.upgrade() {
                                    panel.update(cx, |panel, cx| panel.set_task_enabled(&id, *on, cx));
                                }
                                cx.notify();
                            }
                        })))
                        .child(menu),
                );
            if self.task_delete.as_deref() == Some(id.as_str()) {
                row = row.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().flex_1().text_size(TEXT).child(t("Delete this task? The threads it started are kept.")))
                        .child(Button::new(("task-delete-cancel", ix)).ghost().app_label(t("Cancel")).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.task_delete = None;
                                cx.notify();
                            },
                        )))
                        .child(Button::new(("task-delete-confirm", ix)).danger().app_label(t("Delete")).on_click(cx.listener({
                            let id = id.clone();
                            move |this, _, _, cx| {
                                if let Some(panel) = this.agent_panel.upgrade() {
                                    panel.update(cx, |panel, cx| panel.delete_task(&id, cx));
                                }
                                if this.task_editor.as_ref().is_some_and(|editor| editor.task.id == id) {
                                    this.task_editor = None;
                                }
                                this.task_delete = None;
                                cx.notify();
                            }
                        }))),
                );
            }
            if open {
                row = row.child(self.render_task_editor(cx));
            }
            rows = rows.child(row);
        }
        section.child(Self::card(rows, cx)).into_any_element()
    }

    fn render_task_editor(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let Some(editor) = &self.task_editor else { return div().into_any_element() };
        let settings = cx.entity().downgrade();
        let label = |text: &'static str| div().w(px(120.)).flex_none().pt(px(6.)).text_size(TEXT).child(t(text));
        let field = |name: &'static str, control: AnyElement| div().flex().items_start().child(label(name)).child(control);
        let hint = |text: String| div().text_size(TEXT).text_color(theme.muted_foreground).child(text);
        let narrow = |input: &Entity<InputState>, width: f32| div().w(px(width)).flex_none().child(Input::new(input).text_size(TEXT));

        let kind = editor.kind;
        let kind_menu = Button::new("task-kind").outline().app_label(t(kind.label())).dropdown_caret(true).dropdown_menu({
            let settings = settings.clone();
            move |mut menu, _, _| {
                for option in Kind::ALL {
                    let settings = settings.clone();
                    menu = menu.item(style::menu_item(t(option.label())).checked(option == kind).on_click(move |_, _, cx| {
                        settings
                            .update(cx, |this, cx| {
                                if let Some(editor) = &mut this.task_editor {
                                    editor.kind = option;
                                    editor.error = None;
                                }
                                cx.notify();
                            })
                            .ok();
                    }));
                }
                menu
            }
        });
        let schedule: AnyElement = match kind {
            Kind::Daily => div()
                .flex()
                .flex_col()
                .gap_2()
                .child(div().flex().items_center().gap_2().child(kind_menu).child(narrow(&editor.time, 90.)))
                .child(div().flex().items_center().gap_1().children(WEEKDAYS.iter().enumerate().map(|(day, name)| {
                    let day = day as u32;
                    let on = editor.weekdays.contains(&day);
                    let button = Button::new(("task-day", day as usize)).small().app_label(t(name));
                    if on { button.primary() } else { button.outline() }.on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(editor) = &mut this.task_editor {
                            if !editor.weekdays.contains(&day) {
                                editor.weekdays.push(day);
                            } else {
                                editor.weekdays.retain(|d| *d != day);
                            }
                        }
                        cx.notify();
                    }))
                })))
                .child(hint(t("Pick days to run only on those; none runs every day.").to_string()))
                .into_any_element(),
            Kind::Interval => {
                let unit = editor.unit;
                let unit_menu = Button::new("task-unit").outline().app_label(t(unit.label())).dropdown_caret(true).dropdown_menu({
                    let settings = settings.clone();
                    move |mut menu, _, _| {
                        for option in IntervalUnit::ALL {
                            let settings = settings.clone();
                            menu = menu.item(style::menu_item(t(option.label())).checked(option == unit).on_click(move |_, _, cx| {
                                settings
                                    .update(cx, |this, cx| {
                                        if let Some(editor) = &mut this.task_editor {
                                            editor.unit = option;
                                        }
                                        cx.notify();
                                    })
                                    .ok();
                            }));
                        }
                        menu
                    }
                });
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(kind_menu)
                    .child(div().text_size(TEXT).child(t("every")))
                    .child(narrow(&editor.every, 70.))
                    .child(unit_menu)
                    .into_any_element()
            }
            Kind::Once => div()
                .flex()
                .items_center()
                .gap_2()
                .child(kind_menu)
                .child(narrow(&editor.date, 130.))
                .child(narrow(&editor.time, 90.))
                .into_any_element(),
            Kind::Cron => div()
                .flex()
                .flex_col()
                .gap_2()
                .child(div().flex().items_center().gap_2().child(kind_menu).child(narrow(&editor.cron, 200.)))
                .child(hint(tf(
                    "Minute, hour, day of month, month, day of week, in {zone}.",
                    &[("zone", match editor.task.schedule.kind {
                        crate::tasks::Kind::Cron if !editor.task.schedule.timezone.is_empty() => editor.task.schedule.timezone.clone(),
                        _ => crate::tasks::local_timezone(),
                    })],
                )))
                .into_any_element(),
        };

        // Where runs can go from where the task was made: a bot's chat or a
        // group's, or a new thread each time, or the thread it was made in.
        let name_of = |target: &Target| match (target, &editor.thread) {
            (Target::Thread(id), Some((open, title))) if id == open => Some(title.clone()),
            _ => self.agent_panel.upgrade().and_then(|panel| panel.read(cx).task_target_name(target)),
        };
        let choices: Vec<(Target, bool, String)> = match &editor.target {
            Target::Bot(_) | Target::Group(_) => {
                let name = name_of(&editor.target).unwrap_or_default();
                let mut choices = Vec::new();
                if matches!(editor.target, Target::Bot(_)) {
                    choices.push((editor.target.clone(), true, target_label(&editor.target, true, &name)));
                }
                choices.push((editor.target.clone(), false, target_label(&editor.target, false, &name)));
                choices
            }
            Target::NewThread | Target::Thread(_) => {
                let mut choices = vec![(Target::NewThread, false, t("New thread each run").to_string())];
                let thread = match &editor.target {
                    Target::Thread(id) => Some((*id, name_of(&editor.target).unwrap_or_default())),
                    _ => editor.thread.clone(),
                };
                if let Some((id, title)) = thread {
                    let target = Target::Thread(id);
                    choices.push((target.clone(), false, target_label(&target, false, &title)));
                    choices.push((target.clone(), true, target_label(&target, true, &title)));
                }
                choices
            }
        };
        let fresh = editor.fresh && matches!(editor.target, Target::Thread(_) | Target::Bot(_));
        let picked = choices
            .iter()
            .find(|(target, choice_fresh, _)| *target == editor.target && *choice_fresh == fresh)
            .map_or_else(|| t("Continue a thread").to_string(), |(_, _, label)| label.clone());
        // A bot's or a group's chat answers as they are set up, not as the composer is.
        let own_setup = match &editor.target {
            Target::Bot(_) => Some(t("The bot answers as it is set up when the task runs.")),
            Target::Group(_) => Some(t("The group's bots answer as they are set up when the task runs.")),
            _ => None,
        };
        let continues = !matches!(editor.target, Target::NewThread);
        let current = (editor.target.clone(), fresh);
        let target_menu = Button::new("task-target").outline().app_label(picked).dropdown_caret(true).dropdown_menu({
            let settings = settings.clone();
            move |mut menu, _, _| {
                for (target, choice_fresh, label) in &choices {
                    let settings = settings.clone();
                    let checked = *target == current.0 && *choice_fresh == current.1;
                    let (target, choice_fresh) = (target.clone(), *choice_fresh);
                    menu = menu.item(style::menu_item(label.clone()).checked(checked).on_click(move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                        settings
                            .update(cx, |this, cx| {
                                let panel = this.agent_panel.upgrade();
                                if let Some(editor) = &mut this.task_editor {
                                    // A thread's task runs as the thread does.
                                    if let Target::Thread(id) = target
                                        && let Some(context) = panel.and_then(|panel| panel.read(cx).task_context(Some(id)))
                                    {
                                        editor.context = context;
                                    }
                                    editor.target = target.clone();
                                    editor.fresh = choice_fresh;
                                }
                                cx.notify();
                            })
                            .ok();
                    }));
                }
                menu
            }
        });
        let context_label = self
            .agent_panel
            .upgrade()
            .map(|panel| panel.read(cx).task_context_label(&editor.context, cx))
            .unwrap_or_default();

        div()
            .when(!editor.is_new, |this| this.mt_1())
            .when(editor.is_new, |this| this.mb_3())
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .flex()
            .flex_col()
            .gap_3()
            .child(field(
                "Name",
                div().flex_1().min_w_0().child(Input::new(&editor.title).text_size(TEXT)).into_any_element(),
            ))
            .child(field(
                "Prompt",
                div()
                    .flex_1()
                    .min_w_0()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.input)
                    .child(Textarea::new(&editor.prompt).text_size(TEXT).appearance(false).bordered(false))
                    .into_any_element(),
            ))
            .child(field("Schedule", schedule))
            .child(field(
                "Destination",
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(div().flex().child(target_menu))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().flex_1().min_w_0().child(hint(match own_setup {
                                Some(text) => text.to_string(),
                                None => context_label,
                            })))
                            .when(!continues, |this| {
                                this.child(
                                    Button::new("task-context")
                                        .ghost()
                                        .app_label(t("Use the composer's settings"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let target_device = this.task_device.clone();
                                            let context = this
                                                .agent_panel
                                                .upgrade()
                                                .and_then(|panel| {
                                                    panel.read(cx).task_context_for_device(None, target_device.as_deref())
                                                });
                                            if let Some(editor) = &mut this.task_editor {
                                                match context {
                                                    Some(context) => editor.context = context,
                                                    None => editor.error = Some(t("Pick an agent in the composer first.").into()),
                                                }
                                            }
                                            cx.notify();
                                        })),
                                )
                            }),
                    )
                    .child(hint(
                        t("A run that needs an approval waits until someone answers it.").to_string(),
                    ))
                    .into_any_element(),
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(TEXT)
                            .text_color(theme.danger)
                            .children(editor.error.clone()),
                    )
                    .child(Button::new("task-cancel").ghost().app_label(t("Cancel")).on_click(cx.listener(|this, _, _, cx| {
                        this.task_editor = None;
                        cx.notify();
                    })))
                    .child(
                        Button::new("task-save")
                            .primary()
                            .app_label(t("Save"))
                            .on_click(cx.listener(|this, _, _, cx| this.save_task(cx))),
                    ),
            )
            .into_any_element()
    }
}

/// Where a task's runs go, as its editor and list say it: `name` is the
/// thread's, the bot's or the group's.
fn target_label(target: &Target, fresh: bool, name: &str) -> String {
    let name = || vec![("name", name.to_string())];
    match (target, fresh) {
        (Target::NewThread, _) => t("New thread each run").to_string(),
        (Target::Thread(_), false) => tf("Continue “{name}”", &name()),
        (Target::Thread(_), true) => tf("Continue “{name}”, a new session each run", &name()),
        (Target::Bot(_), false) => tf("In {name}'s chat", &name()),
        (Target::Bot(_), true) => tf("In {name}'s chat, a new topic each run", &name()),
        (Target::Group(_), _) => tf("In the group {name}", &name()),
    }
}
