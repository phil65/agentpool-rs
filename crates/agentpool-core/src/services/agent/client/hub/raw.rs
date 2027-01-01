//! A one-off request on the same connection as the host. Only its response goes elsewhere.
//! Notifications are copied in arrival order, including ones the typed client does not know.

use super::*;

pub(super) struct PendingRaw {
    reply: Sender<Value>,
    notify: Box<dyn FnMut(&Value) + Send>,
}

impl Hub {
    /// Send through the usual hooks and version adapter. The observer runs under the hub lock
    /// and must only collect the notification. A notification of our own has no reply.
    pub async fn raw(
        &self,
        method: String,
        params: Value,
        notification: bool,
        notify: impl FnMut(&Value) + Send + 'static,
    ) -> Result<Value, Error> {
        struct Waiting<'a>(&'a Hub, AskId);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                self.0.lock().raw.remove(&self.1);
            }
        }

        let (reply, answer) = async_channel::bounded(1);
        let key = {
            let mut state = self.lock();
            let mut links = state.links.keys().copied();
            let link = links.next().ok_or_else(|| failed("The agent has ended."))?;
            if links.next().is_some() {
                return Err(failed(
                    "The agent is restarting. Try again once it has started.",
                ));
            }
            if notification {
                state.host_says(link, RawJsonRpcMessage::notification(method, params)?);
                return Ok(Value::Null);
            }
            let id = RawJsonRpcId::Str(format!("{OWN}{}", state.next()));
            let message = RawJsonRpcMessage::request(method, params, id.clone())?;
            let key = (link, id);
            state.raw.insert(
                key.clone(),
                PendingRaw {
                    reply,
                    notify: Box::new(notify),
                },
            );
            // As for a viewer's forwarded request. Raw session operations don't open or close
            // sessions on the host's behalf.
            (state.links[&link].to_agent)(message);
            key
        };
        let _waiting = Waiting(self, key);
        answer
            .recv()
            .await
            .map_err(|_| failed("The agent ended before it answered."))
    }
}

impl State {
    pub(super) fn observe_raw(&mut self, link: u64, message: &RawJsonRpcMessage) -> bool {
        match message {
            RawJsonRpcMessage::Response(response) => {
                if let Some(call) = self.raw.remove(&(link, response.id().clone())) {
                    let _ = call.reply.try_send(json!(message));
                    return true;
                }
            }
            RawJsonRpcMessage::Notification(_) => {
                let mut value = None;
                for ((of, _), call) in &mut self.raw {
                    if *of == link {
                        (call.notify)(value.get_or_insert_with(|| json!(message)));
                    }
                }
            }
            RawJsonRpcMessage::Request(_) => {}
        }
        false
    }
}
