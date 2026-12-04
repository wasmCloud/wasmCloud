//! P3 fixture, owner of the `token` resource. The caller creates one here and
//! lends it down the chain; every `greet` on it lands back in this component.

use std::cell::Cell;

mod bindings {
    wit_bindgen::generate!({
        world: "producer",
        generate_all,
    });
}

use bindings::exports::wasmcloud::borrow_test_p3::factory::{Guest, GuestToken};

struct Component;

impl Guest for Component {
    type Token = TokenState;
    async fn read_token(
        input: wit_bindgen::FutureReader<
            Option<bindings::exports::wasmcloud::borrow_test_p3::factory::Token>,
        >,
    ) -> String {
        input.await.unwrap().get::<TokenState>().greet()
    }

    async fn echo_token(
        input: wit_bindgen::FutureReader<
            Option<bindings::exports::wasmcloud::borrow_test_p3::factory::Token>,
        >,
    ) -> wit_bindgen::StreamReader<bindings::exports::wasmcloud::borrow_test_p3::factory::Token>
    {
        let token = input.await.unwrap();
        let (mut writer, reader) = bindings::wit_stream::new();
        wit_bindgen::spawn_local(async move {
            writer.write_all(vec![token]).await;
        });
        reader
    }
}

pub struct TokenState {
    name: String,
    greets: Cell<u32>,
}

impl GuestToken for TokenState {
    fn new(name: String) -> Self {
        Self {
            name,
            greets: Cell::new(0),
        }
    }

    fn greet(&self) -> String {
        self.greets.set(self.greets.get() + 1);
        format!("hello {}", self.name)
    }

    fn greets(&self) -> u32 {
        self.greets.get()
    }
}

bindings::export!(Component with_types_in bindings);
