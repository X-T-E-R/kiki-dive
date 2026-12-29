//! Argument checks only. Admission and desktop state belong to the owner.

use super::{Action, ActionBlock, ControlError, Update};
use crate::{
    desktop::{NormPoint, Rect},
    models::Target,
    overlay::OverlayShape,
};

pub struct ControlValidation;

impl ControlValidation {
    /// `Some(0)` disables the model timeout limit (no cap).
    pub fn model_timeout_secs(_value: Option<u64>) -> Result<(), ControlError> {
        Ok(())
    }

    pub(super) fn model_timeout(_timeout: std::time::Duration) -> Result<(), ControlError> {
        Ok(())
    }

    pub(super) fn normalize(update: &mut Update) {
        match update {
            Update::Ready(Action::Key { chord }) => {
                for key in chord {
                    if key == "\x08" {
                        *key = "Backspace".into();
                    }
                }
            }
            Update::Ready(Action::Text(text)) if text == "\x08" => {
                *update = Update::Ready(Action::Key {
                    chord: vec!["Backspace".into()],
                });
            }
            _ => {}
        }
    }

    pub fn update(update: &Update) -> Result<(), ControlError> {
        match update {
            Update::Begin(_) => Ok(()),
            Update::Delta(text) | Update::Cancelled(text) => nonblank(text),
            Update::Ready(action) => Self::action(action),
            Update::Block(block) => Self::action_block(block),
            Update::SemanticAction {
                intent,
                target,
                expected_effect,
            } => {
                require(
                    !intent.trim().is_empty(),
                    "intent must be a nonblank string",
                )?;
                if !intent.eq_ignore_ascii_case("clipboard_paste") {
                    require(
                        !target.trim().is_empty(),
                        "target must be a nonblank string",
                    )?;
                }
                require(
                    !expected_effect.trim().is_empty(),
                    "expected_effect must describe the expected change",
                )
            }
            Update::SceneDelta { changes, .. } => {
                require(changes.len() <= 128, "Expected at most 128 shapes")?;
                changes.iter().enumerate().try_for_each(|(i, shape)| {
                    Self::shape(shape).map_err(|error| match error {
                        ControlError::InvalidRequest(reason) => {
                            ControlError::InvalidRequest(format!("shapes[{i}].{reason}"))
                        }
                        other => other,
                    })
                })
            }
        }
    }

    pub(super) fn shape(shape: &OverlayShape) -> Result<(), ControlError> {
        match shape {
            OverlayShape::Circle { center, radius_px } => circle(*center, *radius_px),
            OverlayShape::Box { bounds } => rectangle(*bounds),
            OverlayShape::Arrow { from, to } => arrow(*from, *to),
            OverlayShape::Label { at, text } => label(*at, text),
        }
    }

    pub fn action(action: &Action) -> Result<(), ControlError> {
        match action {
            Action::Move { target }
            | Action::Inspect {
                target: Some(target),
            } => check_target("target", target),
            Action::Click { target, count, .. } => {
                check_target("target", target)?;
                require(*count > 0, "Click count must be in [1,255]")
            }
            Action::MouseDown { target, .. } | Action::MouseUp { target, .. } => {
                if let Some(target) = target {
                    check_target("target", target)?;
                }
                Ok(())
            }
            Action::Drag { from, to } => {
                check_target("from", from)?;
                check_target("to", to)
            }
            Action::Scroll { target, delta } => {
                check_target("target", target)?;
                require(
                    *delta != 0 && (-1000..=1000).contains(delta),
                    "scroll.delta must be a nonzero integer in [-1000,1000]",
                )
            }
            Action::Key { chord } => {
                require(!chord.is_empty(), "Empty key chord")?;
                require(
                    chord.iter().all(|key| !key.trim().is_empty()),
                    "chord must contain nonblank key names",
                )
            }
            Action::KeyDown { key } | Action::KeyUp { key } => {
                require(!key.trim().is_empty(), "key must be a nonblank key name")
            }
            Action::ReleaseAll => Ok(()),
            Action::Text(text) => require(!text.is_empty(), "Text must not be empty"),
            Action::Circle { center, radius_px } => circle(*center, *radius_px),
            Action::Box { bounds } => rectangle(*bounds),
            Action::Arrow { from, to } => arrow(*from, *to),
            Action::Label { at, text } => label(*at, text),
            Action::Wait(delay) => require(
                tokio::time::Instant::now().checked_add(*delay).is_some(),
                "Invalid wait",
            ),
            Action::Inspect { target: None } | Action::Stop | Action::Clear => Ok(()),
        }
    }

    pub fn action_block(block: &ActionBlock) -> Result<(), ControlError> {
        require(
            (1..=ActionBlock::MAX_STEPS).contains(&block.steps().len()),
            "Expected 1 to 128 steps",
        )?;
        block
            .steps()
            .iter()
            .try_for_each(|step| Self::action(&step.clone().into()))
    }
}

fn require(valid: bool, message: &str) -> Result<(), ControlError> {
    if valid {
        Ok(())
    } else {
        Err(ControlError::InvalidRequest(message.into()))
    }
}

fn nonblank(text: &str) -> Result<(), ControlError> {
    require(!text.trim().is_empty(), "Expected nonblank text")
}

fn check_target(field: &str, target: &Target) -> Result<(), ControlError> {
    match target {
        Target::Point(p) => point(&format!("{field}.point"), *p),
        Target::Query(query) => require(
            !query.trim().is_empty(),
            &format!("{field}.query must be a nonblank string"),
        ),
    }
}

fn point(field: &str, p: NormPoint) -> Result<(), ControlError> {
    if super::canvas::point(p) {
        return Ok(());
    }
    let axis = if (0.0..=1.0).contains(&p.x) { "y" } else { "x" };
    Err(ControlError::InvalidRequest(format!(
        "{field}.{axis} must be in [0,1]. Express x and y as fractions of screen width and height."
    )))
}

fn circle(center: NormPoint, radius: f64) -> Result<(), ControlError> {
    point("circle.center", center)?;
    require(
        radius.is_finite() && radius > 0.0,
        "circle.radius_px must be positive",
    )
}

fn rectangle(bounds: Rect) -> Result<(), ControlError> {
    require(
        bounds.width > 0 && bounds.height > 0,
        "box.bounds.width and height must be positive",
    )
}

fn arrow(from: NormPoint, to: NormPoint) -> Result<(), ControlError> {
    point("arrow.from", from)?;
    point("arrow.to", to)
}

fn label(at: NormPoint, text: &str) -> Result<(), ControlError> {
    point("label.at", at)?;
    nonblank(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::ActionBlockStep;

    #[test]
    fn relaxed_scroll_scene_delta_and_action_block_limits() {
        let target = Target::Point(NormPoint { x: 0.5, y: 0.5 });
        for ok_delta in [-1000, -120, -1, 1, 120, 1000] {
            ControlValidation::action(&Action::Scroll {
                target: target.clone(),
                delta: ok_delta,
            })
            .unwrap_or_else(|e| panic!("delta={ok_delta} should pass: {e}"));
        }
        for bad_delta in [0, -1001, 1001] {
            assert!(
                ControlValidation::action(&Action::Scroll {
                    target: target.clone(),
                    delta: bad_delta,
                })
                .is_err(),
                "delta={bad_delta} should fail"
            );
        }

        let shape = OverlayShape::Circle {
            center: NormPoint { x: 0.5, y: 0.5 },
            radius_px: 12.0,
        };
        ControlValidation::update(&Update::SceneDelta {
            base_revision: 1,
            changes: vec![shape.clone(); 128],
        })
        .expect("128 shapes should pass");
        assert!(
            ControlValidation::update(&Update::SceneDelta {
                base_revision: 1,
                changes: vec![shape; 129],
            })
            .is_err(),
            "129 shapes should fail"
        );

        assert_eq!(ActionBlock::MAX_STEPS, 128);
        let step = ActionBlockStep::Wait { ms: 10 };
        let block = ActionBlock::new(vec![step.clone(); 128]).expect("128 steps should pass");
        assert_eq!(block.steps().len(), 128);
        assert!(ActionBlock::new(vec![step; 129]).is_err());

        // Forward-compatible deserialization of ActionBlockStep with unknown field.
        let parsed: ActionBlockStep = serde_json::from_str(r#"{"wait":{"ms":25,"future_field":true}}"#)
            .expect("ActionBlockStep must tolerate unknown fields");
        assert_eq!(parsed, ActionBlockStep::Wait { ms: 25 });
    }
}
