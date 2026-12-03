//! Breadcrumbs: in a pushed page's header, the titles of the pages under
//! it on its stack, so a long chain (a library, a film, a person, another
//! film) stays one click from any step of it.

use std::ops::Range;

use adw::prelude::*;
use gtk::glib;

/// More crumbs than this and the middle ones fold into a "…" menu.
const MOST_CRUMBS: usize = 4;

/// Puts a trail in `header`'s title: the pages under `page` on its stack,
/// then `page` itself. Filled each time the page shows, which is the only
/// time what is under it can have changed, and when its title changes.
pub fn attach(page: &adw::NavigationPage, header: &adw::HeaderBar) {
    let trail = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(2)
        .accessible_role(gtk::AccessibleRole::Navigation)
        .css_classes(["breadcrumbs"])
        .build();
    trail.update_property(&[gtk::accessible::Property::Label("Breadcrumbs")]);
    header.set_title_widget(Some(&trail));
    fill(&trail, page);
    {
        let trail = trail.clone();
        page.connect_showing(move |page| fill(&trail, page));
    }
    page.connect_title_notify(move |page| fill(&trail, page));
}

/// Which crumbs show for `count` of them: those before the fold, the
/// folded ones, and those after. Folded, the root stays, and so do the
/// page before the current one and the current one.
fn fold(count: usize) -> (Range<usize>, Range<usize>, Range<usize>) {
    if count <= MOST_CRUMBS {
        (0..count, count..count, count..count)
    } else {
        (0..1, 1..count - 2, count - 2..count)
    }
}

/// The pages under `page` on its stack, root first, and `page` last.
fn crumbs(page: &adw::NavigationPage) -> Vec<adw::NavigationPage> {
    let stack: Vec<adw::NavigationPage> = page
        .ancestor(adw::NavigationView::static_type())
        .and_downcast::<adw::NavigationView>()
        .map(|view| {
            view.navigation_stack()
                .iter::<adw::NavigationPage>()
                .filter_map(Result::ok)
                .collect()
        })
        .unwrap_or_default();
    match stack.iter().position(|p| p == page) {
        Some(at) => stack[..=at].to_vec(),
        // Not pushed yet: only its own title.
        None => vec![page.clone()],
    }
}

fn fill(trail: &gtk::Box, page: &adw::NavigationPage) {
    while let Some(child) = trail.first_child() {
        trail.remove(&child);
    }
    let crumbs = crumbs(page);
    let (before, folded, after) = fold(crumbs.len());
    let last = crumbs.len() - 1;
    for at in before.chain(after.clone()) {
        if at == after.start && !folded.is_empty() {
            trail.append(&fold_button(&crumbs[folded.clone()]));
            trail.append(&separator());
        }
        if at == last {
            trail.append(&current(&crumbs[at]));
        } else {
            trail.append(&crumb(&crumbs[at], None));
            trail.append(&separator());
        }
    }
}

/// A page's title, short enough for a narrow header: ellipsized, whole in
/// its tooltip.
fn title_label(page: &adw::NavigationPage) -> gtk::Label {
    gtk::Label::builder()
        .label(page.title())
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .max_width_chars(20)
        .build()
}

/// A flat button back to `page`; in the "…" menu, `menu` is closed first.
fn crumb(page: &adw::NavigationPage, menu: Option<&gtk::Popover>) -> gtk::Button {
    let button = gtk::Button::builder()
        .child(&title_label(page))
        .tooltip_text(page.title())
        .css_classes(["flat", "crumb"])
        .build();
    let (page, menu) = (page.downgrade(), menu.map(|m| m.downgrade()));
    button.connect_clicked(move |_| {
        if let Some(menu) = menu.as_ref().and_then(glib::WeakRef::upgrade) {
            menu.popdown();
        }
        if let Some(page) = page.upgrade()
            && let Some(view) = page
                .ancestor(adw::NavigationView::static_type())
                .and_downcast::<adw::NavigationView>()
        {
            view.pop_to_page(&page);
        }
    });
    button
}

/// The page shown: not a button, and in bold.
fn current(page: &adw::NavigationPage) -> gtk::Label {
    let label = title_label(page);
    label.add_css_class("heading");
    label
}

/// "…", whose menu lists the folded crumbs, each one a way back.
fn fold_button(folded: &[adw::NavigationPage]) -> gtk::MenuButton {
    let list = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let popover = gtk::Popover::builder().child(&list).build();
    popover.add_css_class("menu");
    for page in folded {
        let button = crumb(page, Some(&popover));
        if let Some(label) = button.child().and_downcast::<gtk::Label>() {
            label.set_xalign(0.0);
        }
        list.append(&button);
    }
    gtk::MenuButton::builder()
        .label("…")
        .tooltip_text("Earlier pages")
        .css_classes(["flat", "crumb"])
        .popover(&popover)
        .build()
}

/// "›" between crumbs: only for the eye, so a screen reader reads the
/// titles alone.
fn separator() -> gtk::Label {
    let label = gtk::Label::builder()
        .label("›")
        .css_classes(["dim-label"])
        .build();
    label.update_state(&[gtk::accessible::State::Hidden(true)]);
    label
}

/// Reading a trail back, for tests here and in the app's.
#[cfg(test)]
pub(crate) mod probe {
    use adw::prelude::*;

    /// The trail in the header of `page` (made by `pages::page`).
    pub fn trail_of(page: &adw::NavigationPage) -> gtk::Box {
        let toolbar = page.child().and_downcast::<adw::ToolbarView>().unwrap();
        let header = first_of::<adw::HeaderBar>(toolbar.upcast_ref()).unwrap();
        header.title_widget().and_downcast::<gtk::Box>().unwrap()
    }

    pub fn first_of<T: IsA<gtk::Widget>>(widget: &gtk::Widget) -> Option<T> {
        if let Some(found) = widget.downcast_ref::<T>() {
            return Some(found.clone());
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            if let Some(found) = first_of(&c) {
                return Some(found);
            }
            child = c.next_sibling();
        }
        None
    }

    /// What the trail reads, "…" for the fold; separators left out.
    pub fn read(trail: &gtk::Box) -> Vec<String> {
        let mut shown = Vec::new();
        let mut child = trail.first_child();
        while let Some(c) = child {
            if let Some(menu) = c.downcast_ref::<gtk::MenuButton>() {
                shown.push(menu.label().unwrap_or_default().to_string());
            } else if let Some(button) = c.downcast_ref::<gtk::Button>() {
                let label = button.child().and_downcast::<gtk::Label>().unwrap();
                shown.push(label.label().to_string());
            } else if let Some(label) = c.downcast_ref::<gtk::Label>()
                && label.label() != "›"
            {
                shown.push(label.label().to_string());
            }
            child = c.next_sibling();
        }
        shown
    }

    /// What the header of `page` (made by `pages::page`) reads.
    pub fn shown(page: &adw::NavigationPage) -> Vec<String> {
        read(&trail_of(page))
    }
}

#[cfg(test)]
mod tests {
    use super::probe::*;
    use super::*;

    #[test]
    fn up_to_four_crumbs_all_show() {
        assert_eq!(fold(4), (0..4, 4..4, 4..4));
    }

    #[test]
    fn five_crumbs_fold_the_middle_two() {
        assert_eq!(fold(5), (0..1, 1..3, 3..5));
    }

    #[test]
    fn six_crumbs_keep_the_root_the_previous_and_the_current() {
        assert_eq!(fold(6), (0..1, 1..4, 4..6));
    }

    fn view_with(titles: &[&str]) -> (adw::NavigationView, Vec<adw::NavigationPage>) {
        gtk::init().unwrap();
        adw::init().unwrap();
        let view = adw::NavigationView::new();
        let root = adw::NavigationPage::builder()
            .title(titles[0])
            .child(&gtk::Label::new(None))
            .build();
        view.add(&root);
        let mut pages = vec![root];
        for title in &titles[1..] {
            let page = crate::pages::page(title, &gtk::Label::new(None));
            view.push(&page);
            pages.push(page);
        }
        (view, pages)
    }

    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_person_page_shows_the_root_and_the_item_before_it() {
        let (_view, pages) = view_with(&["Movies", "Alien", "Sigourney Weaver"]);
        assert_eq!(
            read(&trail_of(&pages[2])),
            ["Movies", "Alien", "Sigourney Weaver"]
        );
    }

    #[test]
    #[ignore = "needs a display; run on its own"]
    fn clicking_the_root_crumb_goes_back_to_the_root() {
        let (view, pages) = view_with(&["Movies", "Alien", "Sigourney Weaver"]);
        let root_crumb = trail_of(&pages[2])
            .first_child()
            .and_downcast::<gtk::Button>()
            .unwrap();
        root_crumb.emit_clicked();
        assert_eq!(view.visible_page().as_ref(), Some(&pages[0]));
    }

    #[test]
    #[ignore = "needs a display; run on its own"]
    fn six_deep_the_middle_folds_into_a_menu() {
        let (_view, pages) = view_with(&[
            "Home",
            "Alien",
            "Ridley Scott",
            "Gladiator",
            "Joaquin Phoenix",
            "Joker",
        ]);
        assert_eq!(
            read(&trail_of(&pages[5])),
            ["Home", "…", "Joaquin Phoenix", "Joker"]
        );
    }

    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_folded_crumb_goes_back_to_its_page() {
        let (view, pages) = view_with(&[
            "Home",
            "Alien",
            "Ridley Scott",
            "Gladiator",
            "Joaquin Phoenix",
            "Joker",
        ]);
        let fold = first_of::<gtk::MenuButton>(trail_of(&pages[5]).upcast_ref()).unwrap();
        let list = fold
            .popover()
            .and_then(|p| p.child())
            .and_downcast::<gtk::Box>()
            .unwrap();
        let folded = read_list(&list);
        assert_eq!(folded, ["Alien", "Ridley Scott", "Gladiator"]);
        let ridley = list
            .first_child()
            .and_then(|b| b.next_sibling())
            .and_downcast::<gtk::Button>()
            .unwrap();
        ridley.emit_clicked();
        assert_eq!(view.visible_page().as_ref(), Some(&pages[2]));
    }

    fn read_list(list: &gtk::Box) -> Vec<String> {
        let mut shown = Vec::new();
        let mut child = list.first_child();
        while let Some(c) = child {
            let label = c
                .downcast_ref::<gtk::Button>()
                .and_then(|b| b.child())
                .and_downcast::<gtk::Label>()
                .unwrap();
            shown.push(label.label().to_string());
            child = c.next_sibling();
        }
        shown
    }

    #[test]
    #[ignore = "needs a display; run on its own"]
    fn going_back_shows_the_shorter_trail() {
        let (view, pages) = view_with(&["Movies", "Alien", "Sigourney Weaver"]);
        view.pop();
        assert_eq!(read(&trail_of(&pages[1])), ["Movies", "Alien"]);
    }
}
