//! One ordered worker thread for project operations. Results return to the interface as closures.

use crate::app::App;
use eframe::egui;
use std::{
    sync::mpsc::{self, Receiver, Sender},
    thread::{self, JoinHandle},
};

type Job = Box<dyn FnOnce() + Send>;
pub type Done = Box<dyn FnOnce(&mut App) + Send>;

/// Delivers a closure to the interface thread and wakes it.
#[derive(Clone)]
pub struct Reply {
    sender: Sender<Done>,
    ctx: egui::Context,
}

impl Reply {
    pub fn send(&self, done: impl FnOnce(&mut App) + Send + 'static) {
        // The receiver is gone only while the application exits.
        let _ = self.sender.send(Box::new(done));
        self.ctx.request_repaint();
    }
}

pub struct Jobs {
    queue: Option<Sender<Job>>,
    worker: Option<JoinHandle<()>>,
    done: Receiver<Done>,
    pub reply: Reply,
}

impl Jobs {
    pub fn start(ctx: egui::Context) -> Self {
        let (queue, jobs) = mpsc::channel::<Job>();
        let (sender, done) = mpsc::channel();
        let worker = thread::spawn(move || {
            for job in jobs {
                job();
            }
        });
        Self {
            queue: Some(queue),
            worker: Some(worker),
            done,
            reply: Reply { sender, ctx },
        }
    }

    /// Runs after every job queued before it.
    pub fn run(&self, job: impl FnOnce() + Send + 'static) {
        if let Some(queue) = &self.queue {
            let _ = queue.send(Box::new(job));
        }
    }

    pub fn finished(&self) -> Vec<Done> {
        self.done.try_iter().collect()
    }

    /// Completes queued work and stops the thread.
    pub fn finish(&mut self) {
        self.queue = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
