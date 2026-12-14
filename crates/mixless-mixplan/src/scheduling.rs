//! Rust pthreads start at default QoS on macOS. Carry the caller's scheduling
//! class into scoped workers so background ordering stays below playback.
#[derive(Clone, Copy)]
pub(crate) struct Scheduling {
    #[cfg(target_os = "macos")]
    class: u32,
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn qos_class_self() -> u32;
    fn pthread_set_qos_class_self_np(class: u32, relative_priority: i32) -> i32;
}

/// Priority of one Best order forecast. Normal uses the default worker
/// class, never the playback pool or a real-time audio thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderPriority {
    Inherit,
    Normal,
}

impl OrderPriority {
    pub(crate) fn enter(self) -> Option<Guard> {
        match self {
            Self::Inherit => None,
            Self::Normal => Some(
                Scheduling {
                    // QOS_CLASS_DEFAULT on Darwin.
                    #[cfg(target_os = "macos")]
                    class: 0x15,
                }
                .enter(),
            ),
        }
    }
}

impl Scheduling {
    pub(crate) fn current() -> Self {
        Self {
            // SAFETY: Darwin's query takes no arguments and has no preconditions.
            #[cfg(target_os = "macos")]
            class: unsafe { qos_class_self() },
        }
    }

    pub(crate) fn enter(self) -> Guard {
        #[cfg(target_os = "macos")]
        {
            let previous = Self::current();
            let target = if self.class == 0 { 0x15 } else { self.class };
            if previous.class == target {
                return Guard(None, std::marker::PhantomData);
            }
            // SAFETY: target came from Darwin or default QoS; zero is valid.
            unsafe {
                pthread_set_qos_class_self_np(target, 0);
            }
            Guard(Some(previous), std::marker::PhantomData)
        }
        #[cfg(not(target_os = "macos"))]
        {
            Guard(None, std::marker::PhantomData)
        }
    }

    pub(crate) fn apply(self) {
        #[cfg(target_os = "macos")]
        {
            // An unspecified pthread uses default QoS. Reused pool workers
            // must not retain an earlier background job's explicit class.
            let class = if self.class == 0 { 0x15 } else { self.class };
            // SAFETY: class came from Darwin; zero is a valid relative priority.
            unsafe {
                pthread_set_qos_class_self_np(class, 0);
            }
        }
    }
}

/// Restore the worker after nested jobs with a different caller QoS.
pub(crate) struct Guard(
    Option<Scheduling>,
    std::marker::PhantomData<std::rc::Rc<()>>,
);
impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(previous) = self.0 {
            previous.apply();
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn unspecified_callers_reset_reused_workers_to_default_qos() {
        std::thread::spawn(|| {
            Scheduling { class: 0x11 }.apply();
            {
                let _foreground = Scheduling { class: 0 }.enter();
                assert_eq!(unsafe { qos_class_self() }, 0x15);
            }
            assert_eq!(unsafe { qos_class_self() }, 0x11);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn normal_order_priority_is_scoped_and_propagates_to_nested_workers() {
        std::thread::spawn(|| {
            Scheduling { class: 0x11 }.apply();
            for (priority, expected) in [
                (OrderPriority::Inherit, 0x11),
                (OrderPriority::Normal, 0x15),
                (OrderPriority::Inherit, 0x11),
            ] {
                let _scope = priority.enter();
                assert_eq!(Scheduling::current().class, expected);
                let classes = crate::order::parallel::map(8, |_| Scheduling::current().class);
                assert!(classes.into_iter().all(|class| class == expected));
            }
            assert_eq!(Scheduling::current().class, 0x11);
        })
        .join()
        .unwrap();
    }
}
