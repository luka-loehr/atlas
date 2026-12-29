import SwiftUI

/// Keep the people column visible while browsing a selection.
struct MacPeopleView: View {
    @Environment(AppModel.self) private var model
    @Environment(MacWindowState.self) private var window
    @State private var persons: [Person] = PeopleMemo.people
    @State private var loaded = !PeopleMemo.people.isEmpty
    @State private var renaming: Person?
    @State private var newName = ""
    @State private var changeFailed = false
    @State private var showHidden = false


    /// Split once per load, not filtered on every update of the page.
    private var humans: [Person] { split.humans }
    private var pets: [Person] { split.pets }
    @State private var split = (humans: [Person](), pets: [Person]())

    private var current: Person? {
        persons.first { $0.id == window.peoplePath.last?.id } ?? humans.first ?? pets.first ?? persons.first
    }

    var body: some View {
        GeometryReader { bounds in
            HStack(spacing: 0) {
                if let person = current {
                    PeopleList(humans: humans, pets: pets, selected: person.id,
                               onOpen: { window.open($0) },
                               onRename: { newName = $0.name ?? ""; renaming = $0 },
                               onHide: hide)
                        .frame(width: floor(bounds.size.width / 3))
                        .background(Color(nsColor: .windowBackgroundColor).ignoresSafeArea(edges: .top))
                    Divider().ignoresSafeArea(edges: .top)
                    PersonPhotos(person: person, query: window.search.trimmingCharacters(in: .whitespacesAndNewlines))
                } else if loaded {
                    ContentUnavailableView("No People", systemImage: "person.crop.circle")
                } else {
                    ProgressView()
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
        .navigationTitle("")
        .onChange(of: current, initial: true) { old, person in
            if old?.id != person?.id { window.inspected = nil }
            if window.peoplePath.last != person { window.peoplePath = person.map { [$0] } ?? [] }
        }
        .toolbar {
            ToolbarItem(placement: .primaryAction) {
                Button("Hidden People", systemImage: "eye.slash") { showHidden = true }
                    .help("People You Hid")
            }
        }
        .sheet(isPresented: $showHidden) {
            HiddenPeopleSheet(library: model.library) { Task { await load() } }
        }
        .task {
            if split.humans.isEmpty { split = Self.split(persons) }
            await load()
        }
        .modifier(nameAlert)
        .changeFailedAlert($changeFailed)
    }

    private func hide(_ person: Person) {
        model.photoIndex.clear()
        persons.removeAll { $0.id == person.id }
        PeopleMemo.people = persons
        split = Self.split(persons)
        Task {
            do {
                try await model.library.client.setPersonHidden(person.id, true)
                await model.photoIndex.refresh(model.library, force: true)
            } catch { await load() }
        }
    }

    private static func split(_ all: [Person]) -> (humans: [Person], pets: [Person]) {
        (all.filter { !$0.isPet }, all.filter(\.isPet))
    }

    private func load() async {
        if let fresh = try? await model.library.client.persons() {
            persons = fresh
            if PeopleMemo.people != fresh || !model.photoIndex.ready {
                await model.photoIndex.refresh(model.library, force: true)
            }
            PeopleMemo.people = fresh
            split = Self.split(fresh)
        }
        loaded = true
    }

    private var nameAlert: NameAlert {
        NameAlert(renaming: $renaming, newName: $newName, save: rename)
    }

    private func rename() {
        guard let person = renaming else { return }
        let name = newName.trimmingCharacters(in: .whitespaces)
        Task {
            do {
                try await model.library.client.renamePerson(person.id, name: name)
                // the open page shows the new name at once
                if let i = window.peoplePath.firstIndex(where: { $0.id == person.id }) {
                    window.peoplePath[i].name = name.isEmpty ? nil : name
                }
                await load()
            } catch {
                changeFailed = true
            }
        }
    }
}

/// Names a person or a pet: a field, Save and Cancel.
private struct NameAlert: ViewModifier {
    @Binding var renaming: Person?
    @Binding var newName: String
    var save: () -> Void

    func body(content: Content) -> some View {
        content.alert(renaming?.isPet == true ? "Name This Pet" : "Name This Person",
                      isPresented: Binding(get: { renaming != nil }, set: { if !$0 { renaming = nil } })) {
            TextField("Name", text: $newName)
            Button("Save", action: save)
            Button("Cancel", role: .cancel) {}
        }
    }
}
