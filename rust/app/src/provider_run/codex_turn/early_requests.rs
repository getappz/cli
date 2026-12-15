use super::*;

#[derive(Default)]
pub(super) struct EarlyRequests(Vec<(Value, Instant)>);

impl EarlyRequests {
    pub(super) fn insert(&mut self, frame: Value, now: Instant) {
        if !self
            .0
            .iter()
            .any(|(pending, _)| pending["id"] == frame["id"])
        {
            self.0.push((frame, now + Duration::from_secs(5)));
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn take(
        &mut self,
        now: Instant,
        mut ready: impl FnMut(&Value) -> bool,
    ) -> Option<Value> {
        let index = self
            .0
            .iter()
            .position(|(frame, deadline)| now >= *deadline || ready(frame))?;
        Some(self.0.remove(index).0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preregistration_requests_wait_for_ownership_without_losing_wire_identity() {
        let now = Instant::now();
        let frame = json!({"id":"approval","method":"item/fileChange/requestApproval",
            "params":{"threadId":"child","turnId":"child-turn","itemId":"file"}});
        let mut pending = EarlyRequests::default();
        pending.insert(frame.clone(), now);
        pending.insert(frame.clone(), now);
        assert!(pending.take(now, |_| false).is_none());
        assert_eq!(pending.take(now, |_| true), Some(frame.clone()));
        assert!(pending.is_empty());
        pending.insert(frame.clone(), now);
        assert_eq!(
            pending.take(now + Duration::from_secs(5), |_| false),
            Some(frame)
        );
        assert!(pending.is_empty());
    }
}
