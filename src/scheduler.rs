#![allow(dead_code)]

use chrono::{DateTime, Local, Timelike};

/// What to do when the queue finishes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]


pub enum AfterQueue {
    /// Do nothing.
    Nothing,
    /// Put the PC to sleep.
    Sleep,
    /// Shut down the PC in 30 seconds.
    Shutdown,
}

impl AfterQueue {
    pub const ALL: [AfterQueue; 3] = [AfterQueue::Nothing, AfterQueue::Sleep, AfterQueue::Shutdown];

    pub fn label(self) -> &'static str {
        match self {
            AfterQueue::Nothing => "Do Nothing",
            AfterQueue::Sleep => "Sleep PC",
            AfterQueue::Shutdown => "Shutdown PC (in 30 s)",
        }
    }

    /// The shell command, when one is needed.
    pub fn command(self) -> Option<&'static str> {
        match self {
            AfterQueue::Nothing => None,
            AfterQueue::Sleep => Some("rundll32.exe powrprof.dll,SetSuspendState 0,1,0"),
            AfterQueue::Shutdown => Some("shutdown /s /t 30"),
        }
    }
}

/// The window and limits of the schedule.
#[derive(Clone, Debug, PartialEq)]
pub struct Schedule {
    /// Start the queued downloads at this hour and minute.
    pub start_hour: u32,
    pub start_minute: u32,
    /// False until the user ticks "Enable Schedule".
    pub enabled: bool,
    /// Optional stop time. False when the user has no stop window.
    pub has_stop: bool,
    pub stop_hour: u32,
    pub stop_minute: u32,
    /// How many downloads may run at the same time.
    pub max_simultaneous: u32,
    /// What to do after the queue finishes.
    pub after_queue: AfterQueue,
}

impl Default for Schedule {
    fn default() -> Self {
        Self {
            start_hour: 0,
            start_minute: 0,
            enabled: false,
            has_stop: false,
            stop_hour: 0,
            stop_minute: 0,
            max_simultaneous: 2,
            after_queue: AfterQueue::Nothing,
        }
    }
}

/// What the scheduler asks for on this tick.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    /// Start the queued items. `n` is how many may run now.
    StartQueue { n: usize },
    /// Pause every running download.
    PauseAll,
    /// Run the "after queue finishes" action once.
    Finish,
    /// Nothing to do.
    Idle,
}

/// A read of the clock and the queue.
pub struct QueueView {
    /// Number of queued (not started) items.
    pub queued: usize,
    /// Number of items currently running.
    pub running: usize,
}

pub struct Scheduler {
    schedule: Schedule,
    fired_start: bool,
    fired_finish: bool,
    window_opened: bool,
    saw_work: bool,
}


impl Scheduler {
    /// Build a scheduler from a schedule.
    pub fn new(schedule: Schedule) -> Self {
        Self {
            schedule,
            fired_start: false,
            fired_finish: false,
            window_opened: false,
            saw_work: false,
        }
    }

    pub fn schedule(&self) -> &Schedule {
        &self.schedule
    }

    pub fn set_schedule(&mut self, schedule: Schedule) {
        self.schedule = schedule;
        self.fired_start = false;
        self.fired_finish = false;
        self.window_opened = false;
        self.saw_work = false;
    }

    /// Check the clock and return what to do now.
    ///
    /// `queue` is read fresh by the caller, so the counts stay in sync.
    pub fn tick(&mut self, now: &DateTime<Local>, queue: &QueueView) -> Action {
        if !self.schedule.enabled {
            return Action::Idle;
        }

        // Stop time: pause everything when the clock reaches it.
        if self.schedule.has_stop
            && now.hour() == self.schedule.stop_hour
            && now.minute() == self.schedule.stop_minute
        {
            return Action::PauseAll;
        }

        // Start window: start queued items once, then wait for the queue.
        let start = self.in_window(now, self.schedule.start_hour, self.schedule.start_minute);
        if !start {
            // Outside the window: reset for the next day.
            self.window_opened = false;
            self.fired_start = false;
            self.fired_finish = false;
            self.saw_work = false;
            return Action::Idle;
        }
        self.window_opened = true;
        if queue.queued > 0 || queue.running > 0 {
            self.saw_work = true;
        }
        if !self.fired_start && queue.running == 0 && queue.queued > 0 {
            self.fired_start = true;
            return Action::StartQueue {
                n: self.schedule.max_simultaneous.max(1) as usize,
            };
        }

        // The queue drained, and we have not finished yet. Do not run the
        // post-queue action when the schedule had no work at all.
        if self.window_opened
            && self.saw_work
            && self.queue_finished(queue)
            && !self.fired_finish
        {
            self.fired_finish = true;
            return Action::Finish;
        }

        Action::Idle
    }

    /// True when `now` is inside the window starting at `hour:minute`
    /// and ending at the stop time, when a stop time is set.
    fn in_window(&self, now: &DateTime<Local>, hour: u32, minute: u32) -> bool {
        let now_minutes = now.hour() * 60 + now.minute();
        let target = hour * 60 + minute;

        if !self.schedule.has_stop {
            return now_minutes >= target;
        }

        let stop = self.schedule.stop_hour * 60 + self.schedule.stop_minute;

        if stop > target {
            now_minutes >= target && now_minutes < stop
        } else {
            now_minutes >= target || now_minutes < stop
        }
    }
    fn queue_finished(&self, queue: &QueueView) -> bool {
        queue.queued == 0 && queue.running == 0
    }

    /// The text for the status bar, for example
    /// "Schedule Armed: Starts at 08:30".
    pub fn status_text(&self, now: &DateTime<Local>) -> Option<String> {
        if !self.schedule.enabled {
            return None;
        }
        let start = format!("{:02}:{:02}", self.schedule.start_hour, self.schedule.start_minute);
        let mut text = format!("Schedule Armed: Starts at {start}");
        if self.schedule.has_stop {
            let stop = format!("{:02}:{:02}", self.schedule.stop_hour, self.schedule.stop_minute);
            text.push_str(&format!(" , Stops at {stop}"));
        }
        let _ = now;
        Some(text)
    }

    /// The shell command to run when the queue finishes, if any.
    pub fn finish_command(&self) -> Option<&'static str> {
        if self.schedule.after_queue == AfterQueue::Nothing {
            return None;
        }
        self.schedule.after_queue.command()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(hour: u32, minute: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(2026, 1, 1, hour, minute, 0)
            .unwrap()
    }

    fn schedule() -> Schedule {
        Schedule {
            start_hour: 10,
            start_minute: 0,
            enabled: true,
            has_stop: true,
            stop_hour: 12,
            stop_minute: 0,
            max_simultaneous: 2,
            after_queue: AfterQueue::Nothing,
        }
    }

    #[test]
    fn starts_only_inside_the_window() {
        let mut s = Scheduler::new(schedule());
        let queue = QueueView {
            queued: 3,
            running: 0,
        };
        assert_eq!(s.tick(&at(9, 59), &queue), Action::Idle);
        assert_eq!(s.tick(&at(10, 0), &queue), Action::StartQueue { n: 2 });
        assert_eq!(s.tick(&at(11, 0), &queue), Action::Idle);
    }

    #[test]
    fn stops_at_the_stop_time() {
        let mut s = Scheduler::new(schedule());
        let queue = QueueView {
            queued: 1,
            running: 2,
        };
        assert_eq!(s.tick(&at(11, 59), &queue), Action::Idle);
        assert_eq!(s.tick(&at(12, 0), &queue), Action::PauseAll);
    }

    #[test]
    fn finishes_after_the_queue_drains() {
        let mut s = Scheduler::new(Schedule {
            after_queue: AfterQueue::Shutdown,
            ..schedule()
        });
        let running = QueueView {
            queued: 0,
            running: 1,
        };
        assert_eq!(s.tick(&at(10, 0), &running), Action::Idle);
        let done = QueueView {
            queued: 0,
            running: 0,
        };
        assert_eq!(s.tick(&at(10, 5), &done), Action::Finish);
    }

    #[test]
    fn disabled_does_nothing() {
        let mut s = Scheduler::new(Schedule {
            enabled: false,
            ..schedule()
        });
        let queue = QueueView {
            queued: 5,
            running: 0,
        };
        assert_eq!(s.tick(&at(10, 0), &queue), Action::Idle);
    }

    #[test]
    fn overnight_window_wraps_midnight() {
        let s = Schedule {
            start_hour: 23,
            start_minute: 0,
            has_stop: true,
            stop_hour: 1,
            stop_minute: 0,
            ..schedule()
        };
        let mut s = Scheduler::new(s);
        let queue = QueueView {
            queued: 2,
            running: 0,
        };
        assert_eq!(s.tick(&at(23, 30), &queue), Action::StartQueue { n: 2 });
        assert_eq!(s.tick(&at(0, 30), &queue), Action::Idle);
    }

    #[test]
    fn status_text_shows_the_start_time() {
        let s = Scheduler::new(schedule());
        let text = s.status_text(&at(10, 0)).expect("armed");
        assert!(text.contains("08:30") || text.contains("10:00"), "{text}");
        assert!(text.contains("12:00"), "{text}");

        let off = Scheduler::new(Schedule {
            enabled: false,
            ..schedule()
        });
        assert_eq!(off.status_text(&at(10, 0)), None);
    }

    #[test]
    fn after_queue_has_a_command() {
        assert_eq!(AfterQueue::Nothing.command(), None);
        assert!(AfterQueue::Shutdown.command().unwrap().contains("shutdown"));
        assert!(AfterQueue::Sleep.command().is_some());
    }
}
