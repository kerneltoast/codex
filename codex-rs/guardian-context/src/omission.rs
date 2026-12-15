use crate::Budgeted;
use crate::ComposedContext;
use crate::Retention;
use crate::composition::SectionContent;
use crate::composition::SectionDelivery;
use codex_protocol::models::ContentItem;

pub(crate) const HISTORICAL_OMISSION_NOTICE: &str = "Host notice: older original transcript entries were omitted entirely from this review input. They may contain restrictions or revoked permissions. Remaining historical grants do not establish that omitted restrictions are absent or revoked. Do not approve an action that depends on missing originals or on assuming that an omitted restriction does not apply.";

impl ComposedContext {
    pub(crate) fn omissible_history(
        &self,
    ) -> impl Iterator<Item = (usize, usize, &SectionContent)> {
        let mut history = self
            .sections
            .iter()
            .enumerate()
            .flat_map(|(section_index, section)| {
                let items = match &section.delivery {
                    SectionDelivery::UserContent(content) => content.as_slice(),
                    _ => &[],
                };
                items.iter().enumerate().filter_map(move |(index, item)| {
                    (item.retention == Retention::Historical && !item.protected).then_some((
                        section_index,
                        index,
                        &item.content,
                    ))
                })
            });

        // Keep the newest eligible entry even if that makes the review too large
        let _ = history.next_back();
        history
    }

    /// Reports a host-created whole-history omission, never an evidence-body claim
    pub fn has_omitted_original_history(&self) -> bool {
        self.sections.iter().any(|section| {
            section.id == "prior_budget_omission"
                || (section.id == "budget_omission"
                    && matches!(&section.delivery, SectionDelivery::UserContent(items)
                        if items.iter().any(|item| matches!(&item.content,
                            SectionContent::Other(ContentItem::InputText { text })
                                if text == HISTORICAL_OMISSION_NOTICE))))
        })
    }

    /// Re-presents the bounded host warning after a previous review omitted originals.
    /// This scaffold remains protected under both budget policies and conveys no source proof.
    pub fn retain_original_history_omission(&mut self) {
        if self.has_omitted_original_history() {
            return;
        }
        self.sections.push(crate::composition::SectionOutput {
            id: "prior_budget_omission",
            delivery: SectionDelivery::UserContent(vec![Budgeted::protected(
                HISTORICAL_OMISSION_NOTICE.to_owned().into(),
            )]),
        });
    }

    /// Splits the protected host warning so a transport can give it its own context kind
    pub fn take_original_history_omission(&mut self) -> Self {
        let sections = self
            .sections
            .iter()
            .filter(|section| section.id == "prior_budget_omission")
            .cloned()
            .collect();
        self.sections
            .retain(|section| section.id != "prior_budget_omission");
        Self {
            sections,
            // This context contains only the host omission notice, with no pending action
            ..Default::default()
        }
    }
}
