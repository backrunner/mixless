//! Library progress follows the running job even when memory changes its model.
use mixless_stems::{Progress, StemModel};

pub(super) fn label(model: StemModel, progress: Progress) -> String {
    use Progress::*;

    match progress {
        Downloading {
            model: file,
            percent,
        } if model.six() => {
            let name = if file == model.artifact().name {
                model.name()
            } else if file == mixless_protocol::STEM_NOTES.name {
                "Basic Pitch"
            } else {
                "model"
            };
            format!("Downloading {name} ({percent}%)")
        }
        Loading if model.six() => format!("Loading {}", model.name()),
        Separating(p) if model.six() => format!("{} (separating, {p}%)", model.name()),
        WaitingForResources => "Stems (waiting for resources)".into(),
        Downloading { percent, .. } => format!("Stems (downloading model, {percent}%)"),
        Loading => "Stems (loading models)".into(),
        Separating(p) => format!("Stems (separating, {p}%)"),
        Notes { stem, percent } => format!("Stems ({stem} notes, {percent}%)"),
        Saving => "Stems (saving)".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use StemModel::*;

    #[test]
    fn show_the_selected_separator_and_the_actual_download() {
        let downloading = |name: &str| Progress::Downloading {
            model: name.to_owned(),
            percent: 15,
        };
        for model in [DeFormerM, DeFormerS] {
            assert_eq!(
                label(model, downloading(model.artifact().name)),
                format!("Downloading {} (15%)", model.name())
            );
            assert_eq!(
                label(model, downloading(mixless_protocol::STEM_NOTES.name)),
                "Downloading Basic Pitch (15%)"
            );
            assert_eq!(
                label(model, Progress::Separating(67)),
                format!("{} (separating, 67%)", model.name())
            );
        }
        assert_eq!(
            label(Four, Progress::Separating(67)),
            "Stems (separating, 67%)"
        );
        assert_eq!(
            label(Four, downloading(Four.artifact().name)),
            "Stems (downloading model, 15%)"
        );
    }
}
