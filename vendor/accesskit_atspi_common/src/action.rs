// Copyright 2022 The AccessKit Authors. All rights reserved.
// Licensed under the Apache License, Version 2.0 (found in
// the LICENSE-APACHE file) or the MIT license (found in
// the LICENSE-MIT file), at your option.

use serde::{Deserialize, Serialize};
use std::{future::Future, ops::Range, pin::Pin};
use zvariant::Type;

#[derive(Deserialize, Serialize, Type)]
pub struct Action {
    pub localized_name: String,
    pub description: String,
    pub key_binding: String,
}

/// An atomic AT-SPI edit with Unicode scalar offsets, independent of the selection.
pub enum EditableTextOperation {
    Replace(Range<i32>, String),
    Copy(Range<i32>),
    Cut(Range<i32>),
    Paste(i32),
}

pub type EditableTextReply = Pin<Box<dyn Future<Output = bool> + Send>>;
