use std::collections::BTreeSet;

use brender_protocol::client::{ActualReport, SpendGroup, SpendLines, SpendReport};

use crate::{BrenderApi, ClientError, Result, api::RequestKind};

impl BrenderApi {
    pub async fn read_spend(
        &self,
        first_day: Option<&str>,
        last_day: Option<&str>,
        group_by: SpendGroup,
    ) -> Result<SpendReport> {
        let mut params: Vec<(&str, String)> = vec![("group_by", group_by.to_string())];
        if let Some(first) = first_day {
            params.push(("first_day", first.to_owned()));
        }
        if let Some(last) = last_day {
            params.push(("last_day", last.to_owned()));
        }
        self.call(self.get("spend").query(&params), RequestKind::Idempotent)
            .await
    }

    pub async fn read_spend_lines(
        &self,
        first_day: Option<&str>,
        last_day: Option<&str>,
    ) -> Result<SpendLines> {
        let mut all_entries = Vec::new();
        let mut all_corrections = Vec::new();
        let mut page: Option<String> = None;
        let mut seen_pages = BTreeSet::new();
        loop {
            let mut params: Vec<(&str, String)> = Vec::new();
            if let Some(first) = first_day {
                params.push(("first_day", first.to_owned()));
            }
            if let Some(last) = last_day {
                params.push(("last_day", last.to_owned()));
            }
            if let Some(cursor) = &page {
                params.push(("page", cursor.clone()));
            }
            let chunk: SpendLines = self
                .call(
                    self.get("spend/lines").query(&params),
                    RequestKind::Idempotent,
                )
                .await?;
            all_entries.extend(chunk.entries);
            all_corrections.extend(chunk.corrections);
            let Some(next) = chunk.next_page else {
                return Ok(SpendLines {
                    entries: all_entries,
                    corrections: all_corrections,
                    next_page: None,
                });
            };
            if next.is_empty() || !seen_pages.insert(next.clone()) {
                return Err(ClientError::Json);
            }
            page = Some(next);
        }
    }

    pub async fn read_spend_actual(
        &self,
        first_day: Option<&str>,
        last_day: Option<&str>,
    ) -> Result<ActualReport> {
        let mut params: Vec<(&str, String)> = Vec::new();
        if let Some(first) = first_day {
            params.push(("first_day", first.to_owned()));
        }
        if let Some(last) = last_day {
            params.push(("last_day", last.to_owned()));
        }
        self.call(
            self.get("spend/actual").query(&params),
            RequestKind::Idempotent,
        )
        .await
    }
}
